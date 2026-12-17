import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { createGivenGiftStore } from "./given-gifts.js";
import { createWalletDriver } from "./wallet-driver.js";
import { makeView } from "./wallet-view.js";
import { createGiftClaims } from "./gift-claims.js";

// Import production orchestration with controlled browser/network adapters.
// Only the React event-handler tests evaluate UI source in a VM.
const main = fs.readFileSync(new URL("./main.jsx", import.meta.url), "utf8");

const SECRET_A = "01".repeat(16);
const SECRET_B = "02".repeat(16);
const COIN_A = "03".repeat(32);
const COIN_B = "04".repeat(32);
// The wallet the tests' claims are made for, as the claim's view names it.
const CLAIMER = makeView("claimer", "copy-1", 1);

function giftContext({ stored = new Map(), sweep, courier = "https://courier.example", now, wallet } = {}) {
  let elapsed = 0;
  const sent = new Set();
  // The gift accounts whose sweep has signed its payment, and to what.
  const signed = new Set();
  const signedTo = new Map();
  const credited = new Set();
  wallet ??= {
    history: () => [...credited].map((coin) => ({ direction: "received", coin })),
    set_collect_couriers: () => {},
    with_courier: (request, url) => ({ ...request, courier: url }),
    receive: async () => { for (const coin of sent) credited.add(coin); },
  };
  const context = {
    ensureReady: async () => {},
    giftStatus: async () => ({ status: "ready" }),
    localStorage: {
      get length() { return stored.size; },
      key: (index) => [...stored.keys()][index] ?? null,
      getItem: (key) => stored.get(key) ?? null,
      setItem: (key, value) => stored.set(key, value),
      removeItem: (key) => stored.delete(key),
    },
    ShieldedCsvWallet: {
      gift_address: (_network, secret) => secret === SECRET_A ? "address-a" : "address-b",
      // `sweep_gift` never signs: the tests' `sweep` is handed the request
      // the sweep was signed to, for those that look at its destination.
      sweep_gift: async (giftNetwork, secret, timeout) => {
        const args = [giftNetwork, secret, signedTo.get(secret), timeout];
        let result;
        try {
          result = await sweep(...args);
        } catch (e) {
          // The signature was proven dead and dropped: unsigned again.
          if (e?.giftCode === "SweepUnsigned") signed.delete(secret);
          throw e;
        }
        const coin = args[1] === SECRET_A ? COIN_A : COIN_B;
        if (result.delivered) sent.add(coin);
        stored.set(`shielded_csv_gift_${args[1] === SECRET_A ? "address-a" : "address-b"}`, "saved gift state");
        return { coin, ...result };
      },
      clear_gift: (_network, secret) => stored.delete(`shielded_csv_gift_${secret === SECRET_A ? "address-a" : "address-b"}`),
      prepare_gift_sweep: async (_network, secret) => signed.has(secret) ? null : {
        recipient: () => null,
        sign: async (request) => { signed.add(secret); signedTo.set(secret, request); },
        free: () => {},
      },
    },
    // Model a request issued while the user selected "no courier".
    takeIssuedRequest: () => ({ address: "recipient", courier: null }),
    navigator: {}, network: { courier: null }, DEFAULT_COURIER: courier,
    Date: { now: now ?? (() => elapsed) }, setTimeout: (fn) => { elapsed += 5000; fn(); },
    // The claim's wallet turn (`bound`): the wallet here, while the view
    // the claim was made for is its, unless a test says otherwise.
    bound: async (view, fn) => {
      assert.equal(view, CLAIMER, "every step of the claim is the claiming wallet's");
      return fn(wallet);
    },
    // A new sweep's signing, under the wallet's lock: to `issued`, which
    // the wallet here holds, unless a test says otherwise.
    signSweep: async (issued, recipient, sign) => sign(recipient ?? issued),
  };
  context.ShieldedCsvWallet.gift_status = () => context.giftStatus();
  const claims = createGiftClaims({
    storage: context.localStorage, network: context.network, defaultCourier: courier,
    walletDriver: { bound: (...args) => context.bound(...args) },
    ensureReady: context.ensureReady, shieldedCsvWallet: context.ShieldedCsvWallet,
    takeRequest: context.takeIssuedRequest,
    createInvoice: async () => { throw new Error("an ahead request is available"); },
    withGiftLock: (name, body) => context.navigator.locks ? context.navigator.locks.request(name, body) : body(),
    signSweep: (view, issued, recipient, sign) => {
      assert.equal(view, CLAIMER, "signed only for the claiming wallet");
      return context.signSweep(issued, recipient, (destination) => sign(destination, wallet));
    },
    now: context.Date.now, waitMs: 120_000,
    sleep: () => new Promise((resolve) => context.setTimeout(resolve)),
  });
  // The tests claim for the one wallet, CLAIMER.
  Object.assign(context, claims, {
    giftStatus: context.giftStatus,
    claimGift: (secret, onProgress) => claims.claimGift(CLAIMER, secret, onProgress),
    sweepGift: (secret, onProgress) => claims.sweepGift(CLAIMER, secret, onProgress),
  });
  return context;
}


// The one wallet these tests give from, as the screen's view names it.
const GIVER = makeView("giver", "copy-1", 1);

// The giver's side, for that wallet.
function giftGiver(context) {
  const giver = GIVER;
  const { giveGift } = createWalletDriver({
    locked: context.serialized, getWallet: context.requireWallet, viewOf: () => giver,
    publicationRetries: { record: () => {} },
    ensureReady: context.ensureReady, defaultCourier: context.DEFAULT_COURIER,
    giftSecret: () => context.ShieldedCsvWallet.gift_secret(),
  });
  return (...args) => giveGift(giver, ...args);
}

test("an unlanded gift times out and retains its recovery state", async () => {
  let now = 0;
  let attempts = 0;
  const stored = new Map();
  const context = giftContext({ stored, now: () => now, sweep: async () => {
    attempts++;
    assert.ok(attempts < 4, "must stop retrying once the deadline expires");
    stored.set("shielded_csv_gift_address-a", "saved gift state");
    now += 120_000;
    return { delivered: false };
  } });
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), /still landing/);
  assert.equal(attempts, 2);
  assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A]);
  assert.equal(stored.get("shielded_csv_gift_address-a"), "saved gift state");
});

test("overlapping gifts retain independent recovery entries across reload", async () => {
  const stored = new Map();
  let finishA, finishB;
  const a = new Promise((resolve) => { finishA = resolve; });
  const b = new Promise((resolve) => { finishB = resolve; });
  const sweep = async (_network, secret) => {
    await (secret === SECRET_A ? a : b);
    return { delivered: true };
  };
  const context = giftContext({ stored, sweep });
  const secondTab = giftContext({ stored, sweep });
  const runA = context.sweepGift(SECRET_A, () => {});
  const runB = secondTab.sweepGift(SECRET_B, () => {});
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(new Set(context.pendingGifts()), new Set([SECRET_A, SECRET_B]));
  finishA();
  await runA;
  // A new page reads the same browser storage and resumes B, not A.
  const reloaded = giftContext({ stored });
  assert.deepEqual(Array.from(reloaded.pendingGifts()), [SECRET_B]);
  finishB();
  await runB;
  assert.deepEqual(Array.from(reloaded.pendingGifts()), []);
});

test("gift sweeps name the default courier when ordinary requests have none", async () => {
  let calls = 0;
  const context = giftContext({ sweep: async (_network, _secret, request) => {
    calls++;
    assert.equal(request.address, "recipient");
    assert.equal(request.courier, "https://courier.example");
    return { delivered: true };
  } });
  await context.sweepGift(SECRET_A, () => {});
  assert.equal(calls, 1);
});

test("a network without a courier fails before starting a sweep", async () => {
  let calls = 0;
  const context = giftContext({ courier: null, sweep: async () => { calls++; } });
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), /no courier/);
  assert.equal(calls, 0);
});

test("a legacy gift interrupted before its first sweep keyfile resumes after reload", async () => {
  const stored = new Map([["shielded_csv_pending_gift", SECRET_A]]);
  const recovered = giftContext({ stored, sweep: async () => ({ delivered: true }) });
  let checks = 0;
  recovered.giftStatus = async () => {
    checks++;
    if (checks === 1) throw new Error("courier unavailable");
    return { status: checks === 2 ? "not_ready" : "ready" };
  };
  recovered.rememberGift(SECRET_B);
  const [legacy] = recovered.pendingGifts();
  assert.equal(legacy, SECRET_A);
  assert.deepEqual(await recovered.claimGift(legacy), { alreadyReceived: false, coin: COIN_A });
  assert.equal(checks, 3);
  assert.deepEqual(giftContext({ stored }).pendingGifts(), [SECRET_B]);
});

test("an empty sweep cannot discard a legacy secret with no network label", async () => {
  const stored = new Map([["shielded_csv_pending_gift", SECRET_A]]);
  const context = giftContext({ stored, sweep: async () => {
    throw Object.assign(new Error("empty"), { giftCode: "NothingToSweep" });
  } });
  await assert.rejects(context.claimGift(SECRET_A), /has not arrived/);
  assert.equal(stored.get("shielded_csv_pending_gift"), SECRET_A);
  // Found empty here, it is no longer resumed on this network as the page
  // opens, and is still pending on any other.
  assert.deepEqual(giftContext({ stored }).pendingGifts(), []);
  const elsewhere = giftContext({ stored });
  elsewhere.ShieldedCsvWallet.gift_address = (_network, secret) => "other-" + secret;
  assert.deepEqual(elsewhere.pendingGifts(), [SECRET_A]);
});

test("a legacy gift set aside is claimed from its link and then forgotten", async () => {
  const stored = new Map([["shielded_csv_pending_gift", SECRET_A]]);
  const waiting = giftContext({ stored, sweep: async () => ({ delivered: true }) });
  waiting.giftStatus = async () => ({ status: "not_ready" });
  await assert.rejects(waiting.claimGift(SECRET_A), /has not arrived/);
  assert.deepEqual(waiting.pendingGifts(), []);
  // A courier that does not answer decides nothing: the entry stays pending.
  const silent = new Map([["shielded_csv_pending_gift", SECRET_B]]);
  const unanswered = giftContext({ stored: silent, sweep: async () => ({ delivered: true }) });
  unanswered.giftStatus = async () => { throw new Error("courier unavailable"); };
  await assert.rejects(unanswered.claimGift(SECRET_B), /still landing/);
  assert.deepEqual(unanswered.pendingGifts(), [SECRET_B]);
  // The link opened again once the gift has arrived.
  const arrived = giftContext({ stored, sweep: async () => ({ delivered: true }) });
  assert.deepEqual(await arrived.claimGift(SECRET_A), { alreadyReceived: false, coin: COIN_A });
  assert.deepEqual([...stored.keys()].filter((key) => /pending|absent/.test(key)), []);
});

test("a legacy gift set aside is looked for again after a day, or once a sweep of it is saved", async () => {
  const HOUR = 60 * 60 * 1000;
  let now = 1_000_000;
  const stored = new Map([["shielded_csv_pending_gift", SECRET_A]]);
  const opened = (sweep) => giftContext({ stored, now: () => now, sweep });
  const waiting = opened(async () => ({ delivered: true }));
  waiting.giftStatus = async () => { now += 60_000; return { status: "not_ready" }; };
  await assert.rejects(waiting.claimGift(SECRET_A), /has not arrived/);
  assert.deepEqual(opened().pendingGifts(), []);
  // The finding that nothing is there stands for a day: a gift can land
  // later than a claim waits, and the next page opening then looks again.
  now += 23 * HOUR;
  assert.deepEqual(opened().pendingGifts(), []);
  now += 2 * HOUR;
  assert.deepEqual(opened().pendingGifts(), [SECRET_A]);
  await assert.rejects(waiting.claimGift(SECRET_A), /has not arrived/);
  assert.deepEqual(opened().pendingGifts(), []);

  // The link opened again once the gift has arrived, and the page closed
  // after the sweep saved its account and before the coin was delivered.
  const interrupted = opened(async () => { now += 200_000; return { delivered: false }; });
  await assert.rejects(interrupted.claimGift(SECRET_A), /still landing/);
  assert.equal(stored.get("shielded_csv_gift_address-a"), "saved gift state");
  assert.deepEqual(opened().pendingGifts(), [SECRET_A]);
  // The saved sweep is resumed whatever was found before it.
  stored.set("shielded_csv_legacy_gift_absent:address-a", String(now));
  assert.deepEqual(opened().pendingGifts(), [SECRET_A]);
  stored.delete("shielded_csv_gift_address-a");
  assert.deepEqual(opened().pendingGifts(), []);
});

test("a marker change preserves pending gifts for the original network", async () => {
  const stored = new Map([["shielded_csv_pending_gift", SECRET_A], ["shielded_csv_gift_address-a", "saved sweep"]]);
  const old = giftContext({ stored, sweep: async () => ({ delivered: true }) });
  old.rememberGift(SECRET_B);
  let sweepAttempts = 0;
  const current = giftContext({ stored, sweep: async () => { sweepAttempts++; return { delivered: false }; } });
  current.ShieldedCsvWallet.gift_address = (_network, secret) => "new-" + secret;
  current.giftStatus = async () => ({ status: "not_ready" });
  assert.deepEqual(current.pendingGifts(), [SECRET_A]);
  await assert.rejects(current.claimGift(SECRET_A), /has not arrived/);
  assert.equal(sweepAttempts, 0);
  assert.deepEqual(current.pendingGifts(), []);
  current.rememberGift(SECRET_B);
  current.forgetGift(SECRET_B);
  assert.deepEqual(new Set(old.pendingGifts()), new Set([SECRET_A, SECRET_B]));
  old.giftStatus = async () => ({ status: "claimed" });
  assert.deepEqual(await old.claimGift(SECRET_A), { alreadyReceived: false, coin: COIN_A });
  assert.deepEqual(old.pendingGifts(), [SECRET_B]);
  assert.deepEqual(current.pendingGifts(), []);
});

test("a gift is never paid if its secret cannot be stored", async () => {
  let paid = false;
  const context = vm.createContext({
    opened: Promise.resolve(),
    walletView: GIVER,
    wallet: { giftAddress: () => "address-a", giveGift: async (_view, _amount, keep) => { keep(SECRET_A); paid = true; } },
    givenGiftStore: createGivenGiftStore({ setItem: () => { throw new Error("storage full"); } }),
    syncGifts: () => {}, setGivingGifts: () => {}, refresh: async () => {},
    // React may defer updates: persistence must happen before scheduling one.
    setGifts: () => {},
    updateGifts: () => {},
  });
  const start = main.indexOf("  const sendGift = async (amount, view) => {");
  const end = main.indexOf("\n  };", start) + "\n  };".length;
  vm.runInContext(`${main.slice(start, end)}\nglobalThis.sendGift = sendGift;`, context);
  await assert.rejects(context.sendGift(4, GIVER), /storage full/);
  assert.equal(paid, false);
});


test("a given gift's link is offered only on the network it was made on", async () => {
  // The record made as the gift is paid carries the address its secret
  // names on that network.
  const stored = new Map();
  const made = giftContext();
  const context = vm.createContext({
    opened: Promise.resolve(),
    walletView: GIVER,
    wallet: { giftAddress: made.giftAddress, giveGift: async (_view, _amount, keep) => keep(SECRET_A), deliverPending: () => {} },
    givenGiftStore: createGivenGiftStore({
      get length() { return stored.size; },
      key: (index) => [...stored.keys()][index] ?? null,
      getItem: (key) => stored.get(key) ?? null,
      setItem: (key, value) => stored.set(key, value),
      removeItem: (key) => stored.delete(key),
    }),
    syncGifts: () => {}, setGivingGifts: () => {}, refresh: async () => {}, giftUrl: (secret) => secret, crypto,
  });
  const start = main.indexOf("  const sendGift = async (amount, view) => {");
  const end = main.indexOf("\n  };", start) + "\n  };".length;
  vm.runInContext(`${main.slice(start, end)}\nglobalThis.sendGift = sendGift;`, context);
  await context.sendGift(4, GIVER);
  const [record] = context.givenGiftStore.list();
  assert.equal(record.address, "address-a");
  assert.equal(made.givenHere(record), true);
  // After a restart under another marker the same secret names another
  // address, and a record from before this was kept says nothing of where
  // it was made: neither link is offered.
  const restarted = giftContext();
  restarted.ShieldedCsvWallet.gift_address = (_network, secret) => "new-" + secret;
  assert.equal(restarted.givenHere(record), false);
  assert.equal(made.givenHere({ secret: SECRET_A }), false);
  // Before the wasm can derive the address it cannot be told either way:
  // that is not "another network", and the row offers nothing meanwhile.
  // A record without an address is known not to be offered even then.
  const loading = giftContext();
  loading.ShieldedCsvWallet.gift_address = () => { throw new Error("wasm not loaded"); };
  assert.equal(loading.givenHere(record), undefined);
  assert.equal(loading.givenHere({ secret: SECRET_A }), false);
  // Unknown offers its link greyed, and no row removes a gift.
  assert.doesNotMatch(main, /onRemoveGift|Remove anyway/);
  assert.match(main, /<CopyLinkAction value=\{giftUrl\(tx\.gift\.secret\)\} disabled=\{unverified \|\| tx\.giftTakingBack\} \/>/);
  // The Activity row offers the link only for a gift made here.
  assert.match(main, /const received = tx\.gift\.status === "claimed" \|\| tx\.giftHere === false;\s+const unverified = tx\.giftHere === undefined && !tx\.giftRefused;/);
  assert.match(main, /if \(!wallet\.givenHere\(g\)\) continue;/);
});

test("the boot's own reloads put the opened link back first, and the landing keeps its gift where it shows", () => {
  // The link is taken out of the address bar at boot; a reload the boot asks
  // for itself (an unused wallet's mark settled) reads it again.
  assert.match(main, /const openedHref = location\.href;[\s\S]*let pendingProtocolPayment = protocolPayload\(\);\s*\/\/[^\n]*\n\s*clearProtocolPayload\(/);
  assert.match(main, /const loadAgain = \(\) => \{\s*try \{ history\.replaceState\(null, "", openedHref\); \} catch \{\}\s*location\.reload\(\);/);
  assert.match(main, /if \(!unused\) return wallet\.unlockStored\(\);\s*if \(!wallet\.hasTakenWallet\(\)\) loadAgain\(\);/);
  // Where the copy of the mark cannot be written, the boot does not load
  // again: it shows the login in place, without unlocking the unused
  // wallet, or opens a wallet whose mark is gone.
  assert.match(main, /else \{\s*prepared = GATED \? null : wallet\.createWallet\(\{ ahead: true \}\);\s*prepared\?\.catch\(\(\) => \{\}\);\s*switchBootScreen\("login"\);/);
  assert.match(main, /if \(wallet\.hasTakenWallet\(\)\) return loadAgain\(\);\s*opened = wallet\.unlockStored\(\);\s*opened\.catch\(\(\) => \{\}\);\s*switchBootScreen\("wallet"\);/);
  // A gift link's secret is kept in this tab until its claim has saved it.
  assert.match(main, /const linkedGiftSecret = giftFromLink\(location\.href\) \?\? keptLandingGift\(\);/);
  assert.match(main, /const giftKept = !giftLink \|\| keepLandingGift\(giftLink\.secret\);/);
  assert.match(main, /stage === "saved" \? \(keptLandingGift\(\) === secret && keepLandingGift\(null\), giftFromLink\(location\.href\) === secret && clearProtocolPayload\(\["gift"\]\)\)/);
  assert.match(main, /const freshGift = giftLink && !wallet\.hasTakenWallet\(\);/);
});

test("a gift link whose secret this tab cannot keep stays in the address bar until its claim has saved it", () => {
  const start = main.indexOf("const GIFT_LANDING_KEY");
  const end = main.indexOf("const keptLandingGift", start);
  const context = vm.createContext({ sessionStorage: { setItem() { throw new Error("storage full"); }, removeItem() {} } });
  vm.runInContext(`${main.slice(start, end)}; globalThis.keep = keepLandingGift;`, context);
  assert.equal(context.keep(SECRET_A), false);
  context.sessionStorage = { setItem() {}, removeItem() {} };
  assert.equal(context.keep(SECRET_A), true);
  // The boot takes the gift out of the address bar only where it was kept.
  assert.match(main, /clearProtocolPayload\(giftKept \? \["pay", "gift", "contact"\] : \["pay", "contact"\]\);/);
  // And a request's payload only, where `keys` says so.
  const clearStart = main.indexOf("function clearProtocolPayload(");
  const clearEnd = main.indexOf("function registerProtocolHandler", clearStart);
  // Each address the page put in the bar, as the browser resolves it.
  const replaced = [];
  const url = vm.createContext({ URL, URLSearchParams, location: { href: `https://wallet.test/#gift=${SECRET_A}` }, history: { replaceState: (...args) => replaced.push(new URL(args[2], url.location.href).href) } });
  vm.runInContext(`${main.slice(clearStart, clearEnd)}; clearProtocolPayload(["pay"]);`, url);
  assert.deepEqual(replaced, []);
  vm.runInContext(`clearProtocolPayload(["gift"]);`, url);
  assert.deepEqual(replaced, ["https://wallet.test/"]);
  // A fragment holding a request and the gift: only the request goes.
  url.location.href = `https://wallet.test/?ref=1#pay=tscsv1request&gift=${SECRET_A}`;
  vm.runInContext(`clearProtocolPayload(["pay"]);`, url);
  assert.equal(replaced.at(-1), `https://wallet.test/?ref=1#gift=${SECRET_A}`);
  // A path that starts `//` stays on this host.
  url.location.href = `https://wallet.test//index.html#gift=${SECRET_A}`;
  vm.runInContext(`clearProtocolPayload(["gift"]);`, url);
  assert.equal(replaced.at(-1), "https://wallet.test//index.html");
});

test("a gift's address is derived once, however often its row is drawn", () => {
  const context = giftContext();
  let derived = 0;
  let loaded = false;
  context.ShieldedCsvWallet.gift_address = (_network, secret) => {
    if (!loaded) throw new Error("wasm is not loaded");
    derived++;
    return secret === SECRET_A ? "address-a" : "address-b";
  };
  const gift = { secret: SECRET_A, address: "address-a" };
  // Unknown before the wasm is in, and asked again once it is.
  assert.equal(context.givenHere(gift), undefined);
  loaded = true;
  for (let i = 0; i < 20; i++) assert.equal(context.givenHere(gift), true);
  assert.equal(context.givenHere({ secret: SECRET_A, address: "address-b" }), false);
  assert.equal(derived, 1);
  assert.equal(context.givenHere({ secret: SECRET_B, address: "address-b" }), true);
  assert.equal(derived, 2);
});

test("reload starts every pending gift and deduplicates the opened link", async () => {
  const claimed = [];
  // The tab's copy of the link's secret (`keepLandingGift`), kept until its claim has saved it.
  let kept = SECRET_A;
  const keptAtSave = [];
  const context = vm.createContext({
    giftLink: { secret: SECRET_A }, freshGift: false,
    opened: Promise.resolve(),
    useState: () => [null, () => {}], useEffect: (effect) => effect(), useRef: (current) => ({ current }),
    keptLandingGift: () => kept, keepLandingGift: (secret) => { kept = secret; },
    giftFromLink: () => null, clearProtocolPayload() {}, location: { href: "https://wallet.test/" },
    // The gifts this browser made, which decide a resumed claim's wording
    // (`givenBy`): none of these.
    allGifts: () => [],
    wallet: {
      hasStoredWallet: () => true,
      pendingGifts: () => [SECRET_A, SECRET_B],
      // The wallet open once it has opened, which each claim is made for.
      getBalance: async () => ({ available: 0, view: CLAIMER }),
      claimGift: async (view, secret, onProgress) => {
        assert.equal(view, CLAIMER, "claimed for the wallet open");
        claimed.push(secret);
        keptAtSave.push(kept);
        onProgress("saved");
        return { alreadyReceived: false };
      },
    },
  });
  // From `givenBy`, which `useGift` asks whose gift a claim is.
  const start = main.indexOf("function givenBy(");
  const end = main.indexOf("// A gift link opened where", start);
  vm.runInContext(`${main.slice(start, end)}; useGift();`, context);
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(claimed, [SECRET_A, SECRET_B]);
  // Held until the claim saved the secret, and gone after.
  assert.equal(keptAtSave[0], SECRET_A);
  assert.equal(kept, null);
});

test("a sweep says its gift is saved for the wallet once its recovery entry is", async () => {
  const stages = [];
  const context = giftContext({ sweep: async () => { throw new Error("stop here"); } });
  await context.sweepGift(SECRET_A, (stage) => {
    stages.push(stage);
    if (stage === "saved") assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A]);
  }).catch(() => {});
  assert.equal(stages[0], "saved");
});

test("a gift sweep never starts if its recovery entry cannot be saved", async () => {
  let calls = 0;
  const context = giftContext({ sweep: async () => { calls++; } });
  context.localStorage.setItem = () => { throw new Error("storage full"); };
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), /storage full/);
  assert.equal(calls, 0);
});


test("pending recovery does not create or claim into an unchosen wallet", () => {
  const context = vm.createContext({
    giftLink: null, freshGift: false, opened: null,
    useState: () => [null, () => {}], useEffect: (effect) => effect(), useRef: (current) => ({ current }),
    wallet: {
      hasStoredWallet: () => false,
      pendingGifts: () => { assert.fail("must wait for a chosen wallet"); },
    },
  });
  // From `givenBy`, which `useGift` asks whose gift a claim is.
  const start = main.indexOf("function givenBy(");
  const end = main.indexOf("// A gift link opened where", start);
  vm.runInContext(`${main.slice(start, end)}; useGift();`, context);
});

test("a failed submit and failed recovery read retain the giver's saved secret", async () => {
  let reads = 0;
  let signedPayment = false;
  const stored = new Map();
  const context = vm.createContext({
    ensureReady: async () => {}, DEFAULT_COURIER: "https://courier.example",
    ShieldedCsvWallet: { gift_secret: () => SECRET_A },
    serialized: async (fn) => fn(),
    requireWallet: () => ({
      history: () => {
        if (++reads === 1) return [];
        throw new Error("wallet history unavailable");
      },
      give: async () => {
        // The wallet persisted its signed payment before the submit failed,
        // and could not confirm from storage how it stands.
        signedPayment = true;
        throw Object.assign(new Error("submit answer lost"), { paymentOutcome: "unknown" });
      },
    }),
    opened: Promise.resolve(),
    givenGiftStore: createGivenGiftStore({
      get length() { return stored.size; }, key: (i) => [...stored.keys()][i] ?? null,
      getItem: (key) => stored.get(key) ?? null,
      setItem: (key, value) => stored.set(key, value),
    }),
    syncGifts: () => {}, setGivingGifts: () => {}, refresh: async () => {},
  });
  const give = giftGiver(context);
  context.walletView = GIVER;
  context.wallet = { giftAddress: () => "address-a", giveGift: (view, ...args) => { assert.equal(view, GIVER, "given from the wallet on screen"); return give(...args); } };
  const sendStart = main.indexOf("  const sendGift = async (amount, view) => {");
  const sendEnd = main.indexOf("\n  };", sendStart) + "\n  };".length;
  vm.runInContext(`${main.slice(sendStart, sendEnd)}\nglobalThis.sendGift = sendGift;`, context);
  await assert.rejects(context.sendGift(4, GIVER), /submit answer lost/);
  assert.equal(signedPayment, true);
  assert.equal(reads, 0, "the wallet's word decides, not the history");
  // Reloading still finds the gift's secret; the failure must not erase it.
  const recovered = context.givenGiftStore.list();
  assert.equal(recovered.length, 1);
  assert.equal(recovered[0].secret, SECRET_A);
  assert.equal(recovered[0].amount, 4);
});


test("destination receive failures retain gift recovery and succeed after reload", async () => {
  const stored = new Map();
  let collected;
  const wallet = {
    history: () => [],
    set_courier: () => assert.fail("the wallet's own courier is not changed"),
    set_collect_couriers: (couriers) => { collected = couriers; },
    with_courier: (request, url) => ({ ...request, courier: url }),
    receive: async () => {
      assert.deepEqual(collected, ["https://courier.example"]);
      throw new Error("validator unavailable");
    },
  };
  const sweep = async () => ({ delivered: true });
  const context = giftContext({ stored, sweep, wallet });
  context.network.courier = "https://custom.example";
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), /validator unavailable/);
  assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A]);
  assert.equal(stored.has("shielded_csv_gift_address-a"), true);

  const reloaded = giftContext({ stored, sweep });
  // A delivered gift's nullifier is already on-ledger. Its retained account
  // must let a reload finish receipt rather than exit as already claimed.
  reloaded.giftStatus = async () => ({ status: "claimed" });
  const result = await reloaded.sweepGift(SECRET_A, () => {});
  assert.equal(result.alreadyReceived, false);
  assert.deepEqual(Array.from(reloaded.pendingGifts()), []);
  assert.equal(stored.has("shielded_csv_gift_address-a"), false);
});

test("a deferred gift receipt is not success and unrelated credits do not complete it", async () => {
  const stored = new Map();
  const wallet = {
    history: () => [{ direction: "received", coin: COIN_B }],
    set_collect_couriers: () => {},
    with_courier: (request, url) => ({ ...request, courier: url }),
    receive: async () => ({ received: [], deferred: 1 }),
  };
  const context = giftContext({ stored, wallet, sweep: async () => ({ delivered: true }) });
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), /waiting.*verify/);
  assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A]);
  assert.equal(stored.has("shielded_csv_gift_address-a"), true);
});

test("gift receipt uses the default courier and verifies the exact credited coin", async () => {
  let collected;
  let credited = false;
  const wallet = {
    history: () => credited ? [{ direction: "received", coin: COIN_A }] : [],
    set_courier: () => assert.fail("the wallet's own courier is not changed"),
    set_collect_couriers: (couriers) => { collected = couriers; },
    with_courier: (request, url) => ({ ...request, courier: url }),
    receive: async () => {
      assert.deepEqual(collected, ["https://courier.example"]);
      credited = true;
    },
  };
  const context = giftContext({ wallet, sweep: async () => ({ delivered: true }) });
  await context.sweepGift(SECRET_A, () => {});
  assert.equal(credited, true);
});

test("a gift credited by the background cycle completes without receiving twice", async () => {
  const wallet = {
    history: () => [{ direction: "received", coin: COIN_A }],
    with_courier: (request, url) => ({ ...request, courier: url }),
    receive: async () => { assert.fail("the exact gift was credited already"); },
  };
  const context = giftContext({ wallet, sweep: async () => ({ delivered: true }) });
  await context.sweepGift(SECRET_A, () => {});
  assert.deepEqual(Array.from(context.pendingGifts()), []);
});


test("claimed status cannot discard another tab's unfinished credit recovery", async () => {
  const stored = new Map();
  let sweeps = 0;
  const context = giftContext({ stored, sweep: async () => { sweeps++; return { delivered: true }; } });
  context.giftStatus = async () => ({ status: "claimed" });
  context.navigator.locks = { request: async (_name, body) => {
    // The other tab's sweep landed while this tab waited for the gift lock,
    // but its destination credit has not completed yet.
    stored.set("shielded_csv_gift_address-a", "saved gift state");
    return body();
  } };
  const result = await context.sweepGift(SECRET_A, () => {});
  assert.equal(sweeps, 1);
  assert.equal(result.alreadyReceived, false);
});

test("courier response text cannot impersonate a terminal gift verdict", async () => {
  for (const message of ["courier returned 503: already received", "courier returned 503: holds no coin"]) {
    const context = giftContext({ sweep: async () => { throw new Error(message); } });
    await assert.rejects(context.sweepGift(SECRET_A, () => {}), (error) => error.message === message);
    assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A]);
  }
});

test("only a typed AlreadySwept verdict completes another copy's gift claim", async () => {
  const context = giftContext({ sweep: async () => {
    throw Object.assign(new Error("terminal verdict"), { giftCode: "AlreadySwept" });
  } });
  const result = await context.sweepGift(SECRET_A, () => {});
  assert.equal(result.alreadyReceived, true);
  assert.deepEqual(Array.from(context.pendingGifts()), []);
});

test("a typed NothingToSweep verdict expires only its own pending claim", async () => {
  const context = giftContext({ sweep: async () => {
    throw Object.assign(new Error("not here yet"), { giftCode: "NothingToSweep" });
  } });
  context.rememberGift(SECRET_B);
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), /has not arrived/);
  assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_B]);
});

test("an unrelated payment between wallet turns cannot make a rejected gift look funded", async () => {
  const history = [];
  let turns = 0;
  const serialized = async (fn) => {
    if (++turns === 2) history.push({ direction: "sent", coin: COIN_B });
    return fn();
  };
  const w = {
    history: () => history,
    give: async () => { throw Object.assign(new Error("previous payment still pending"), { paymentOutcome: "not-made" }); },
  };
  const context = vm.createContext({
    ensureReady: async () => {}, DEFAULT_COURIER: "https://courier.example",
    ShieldedCsvWallet: { gift_secret: () => SECRET_A }, serialized,
    requireWallet: () => w,
  });
  await assert.rejects(giftGiver(context)(4, () => {}), /previous payment still pending/);
  assert.equal(turns, 1, "baseline, payment and failure check must share one wallet lock");
});


test("a gift made before submit failure still returns its recovery link", async () => {
  const history = [];
  let turns = 0;
  const context = vm.createContext({
    ensureReady: async () => {}, DEFAULT_COURIER: "https://courier.example",
    ShieldedCsvWallet: { gift_secret: () => SECRET_A },
    serialized: async (fn) => { turns++; return fn(); },
    requireWallet: () => ({
      history: () => history,
      give: async () => {
        history.push({ direction: "sent", coin: COIN_A });
        // Its coin is in the wallet: made, as the wallet says.
        throw Object.assign(new Error("submit answer lost"), { paymentOutcome: "made" });
      },
    }),
  });
  assert.equal(await giftGiver(context)(4, () => {}), SECRET_A);
  assert.equal(turns, 1);
});


test("a permanent publisher refusal stops gift polling and retains signed recovery state", async () => {
  const stored = new Map();
  let attempts = 0;
  const error = Object.assign(new Error("publisher needs durable storage"), { publisherCode: "PersistenceRequired" });
  const context = giftContext({ stored, sweep: async () => {
    attempts++;
    stored.set("shielded_csv_gift_address-a", "signed pending gift state");
    throw error;
  } });
  await assert.rejects(context.sweepGift(SECRET_A, () => {}), (failure) => failure === error);
  assert.equal(attempts, 1, "operator action is required, so polling cannot help");
  assert.equal(stored.get("shielded_csv_gift_address-a"), "signed pending gift state");
  assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A]);
});

test("a giver's record without an address is located from this network's evidence", async () => {
  const context = giftContext();
  // The wallet open here paid the gift's address on this network.
  assert.equal(await context.locateGiven(SECRET_A, async (address) => address === "address-a"), "address-a");
  // Not paid from this wallet, but its claim is attested here.
  context.giftStatus = async () => ({ status: "claimed" });
  assert.equal(await context.locateGiven(SECRET_A, async () => false), "address-a");
  // A coin proof waiting at the courier is read before it is verified: it
  // is not evidence, and nothing is saved for it. Nor is nothing there, or
  // no answer.
  for (const status of ["ready", "not_ready"]) {
    context.giftStatus = async () => ({ status });
    assert.equal(await context.locateGiven(SECRET_A, async () => false), null);
  }
  context.giftStatus = async () => { throw new Error("courier down"); };
  assert.equal(await context.locateGiven(SECRET_A, async () => { throw new Error("wallet busy"); }), null);
});

test("a sweep not yet signed checks its destination under the wallet's lock, even with its account saved", async () => {
  const swept = [];
  const stored = new Map();
  const context = giftContext({ stored, sweep: async (_network, _secret, request) => { swept.push(request.address); return { delivered: true }; } });
  // An earlier attempt opened and saved the gift's account, then stopped
  // before signing anything. The wallet that issued the destination was
  // removed since, and another is open: the sweep is signed to that one's
  // fresh request, within one hold of its lock.
  stored.set("shielded_csv_gift_address-a", "account saved, nothing signed");
  let held = 0;
  context.signSweep = async (_issued, recipient, sign) => {
    assert.equal(recipient, null);
    held++;
    return sign({ address: "fresh-of-the-wallet-here", courier: null });
  };
  await context.claimGift(SECRET_A);
  assert.equal(held, 1);
  assert.deepEqual(swept, ["fresh-of-the-wallet-here"]);
});

test("a claim whose wallet another tab replaced stops before signing, its gift kept for the wallet open now", async () => {
  const swept = [];
  const context = giftContext({ sweep: async (_network, _secret, request) => { swept.push(request); return { delivered: true }; } });
  // The claim began in one wallet; before its signing turn another tab
  // installed another (`bound` refuses the claim's view).
  let refused = 0;
  context.signSweep = async () => {
    refused++;
    throw Object.assign(new Error("Wallet changed; retry with the current wallet"), { walletChanged: true });
  };
  let error;
  await context.claimGift(SECRET_A).catch((e) => { error = e; });
  assert.equal(error?.walletChanged, true, "the claim says its wallet changed");
  assert.equal(refused, 1, "and stops there, without polling into the wallet open now");
  assert.equal(swept.length, 0, "nothing signed or published");
  assert.deepEqual(Array.from(context.pendingGifts()), [SECRET_A], "the gift stays saved");
});

test("a sweep with no wallet to check its destination signs nothing", async () => {
  const swept = [];
  const context = giftContext({ sweep: async (_network, _secret, request) => { swept.push(request); return { delivered: true }; } });
  context.signSweep = async () => { throw new Error("No wallet is open"); };
  await assert.rejects(context.claimGift(SECRET_A));
  assert.deepEqual(swept, []);
});

test("gift preflight and signed delivery run outside the wallet lock", async () => {
  const steps = [];
  let delivered = false;
  let held = false;
  const context = giftContext({ sweep: async () => {
    assert.equal(held, false);
    steps.push("deliver");
    const result = { delivered };
    delivered = true;
    return result;
  } });
  const prepare = context.ShieldedCsvWallet.prepare_gift_sweep;
  context.ShieldedCsvWallet.prepare_gift_sweep = async (...args) => {
    assert.equal(held, false);
    steps.push("prepare");
    return prepare(...args);
  };
  context.signSweep = async (issued, _recipient, sign) => {
    held = true;
    steps.push("sign");
    try { await sign(issued); } finally { held = false; }
  };
  await context.claimGift(SECRET_A);
  assert.deepEqual(steps, ["prepare", "sign", "deliver", "prepare", "deliver"]);
});

test("an unsigned payment for a removed destination is kept without publication", async () => {
  const stored = new Map([["shielded_csv_gift_address-a", "unsigned payment"]]);
  const context = giftContext({ stored, sweep: async () => assert.fail("unexpected publication") });
  let freed = false;
  context.ShieldedCsvWallet.prepare_gift_sweep = async () => ({
    recipient: () => "removed-destination",
    sign: () => assert.fail("unexpected signature"),
    free: () => { freed = true; },
  });
  context.signSweep = async (_issued, recipient) => {
    assert.equal(recipient, "removed-destination");
    throw Object.assign(new Error("Restore the receiving wallet"), { giftCode: "GiftDestinationMissing" });
  };
  await assert.rejects(context.claimGift(SECRET_A), /Restore the receiving wallet/);
  assert.equal(freed, true);
  assert.equal(stored.get("shielded_csv_gift_address-a"), "unsigned payment");
  assert.deepEqual(context.pendingGifts(), [SECRET_A]);
});

test("a sweep whose saved signature proved dead checks its destination again before signing", async () => {
  let attempts = 0;
  const context = giftContext({ sweep: async () => {
    // The first signature's anchor went stale before it was published.
    if (++attempts === 1) throw Object.assign(new Error("not signed"), { giftCode: "SweepUnsigned" });
    return { delivered: true };
  } });
  let checked = 0;
  context.signSweep = async (issued, recipient, sign) => { checked++; return sign(recipient ?? issued); };
  await context.claimGift(SECRET_A);
  // Signed twice, and the destination checked under the wallet's lock each
  // time; the resume itself never signs.
  assert.equal(checked, 2);
  assert.equal(attempts, 2);
});
