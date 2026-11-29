import { typeAmount } from "./native-amount.js";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
// A 32-byte hex value, as the wallet lists request hashes and mailboxes.
const hex64 = (text) => createHash("sha256").update(String(text)).digest("hex");
import { readFileSync } from "node:fs";
import { webcrypto } from "node:crypto";
import { createRequire } from "node:module";
import { shellActions } from "./shell-actions.js";
import test from "node:test";
import vm from "node:vm";
import { transformSync } from "esbuild";
import { JSDOM } from "jsdom";
import React, { act } from "react";
import { createWalletMetadata } from "../client/src/wallet-metadata.js";
import { makeView, requireView, sameView, walletChanged } from "../client/src/wallet-view.js";
import { createWalletDriver } from "../client/src/wallet-driver.js";
import { createFaucetActions, createTokenStore } from "../client/src/get-coins.js";
import { createFaucetHistory } from "../client/src/faucet-history.js";
import * as faucetAttempts from "../client/src/faucet-attempts.js";
import * as faucetTab from "../client/src/faucet-tab.js";

const dom = new JSDOM("<body></body>", { url: "https://wallet.test" });
globalThis.window = dom.window;
globalThis.document = dom.window.document;
window.HTMLCanvasElement.prototype.getContext = () => ({ fillRect() {}, fill() {}, drawImage() {} });
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
const { createRoot } = await import("react-dom/client");
const require = createRequire(import.meta.url);
const code = transformSync(readFileSync(new URL("../client/src/main.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs", jsxFactory: "h" }).code;
const faucetHookCode = transformSync(readFileSync(new URL("../client/src/use-faucet-asks.js", import.meta.url), "utf8"), { format: "cjs" }).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const motionTags = new Map();
const motion = new Proxy({}, { get: (_, tag) => {
  if (!motionTags.has(tag)) motionTags.set(tag, element(tag));
  return motionTags.get(tag);
} });
const request = (id, memo, amount = 7) => ({ request: id, address: id, memo, amount, paid: 0, created: "2026-11-14T00:00:00.000Z" });
const paymentFailure = (message, outcome = "not-made") => Object.assign(new Error(message), { paymentOutcome: outcome });
const queuedWithAmount = (app, amount) => [...app.host.querySelectorAll('button[aria-label="Queued payment"]')]
  .find(button => button.closest("li")?.textContent.includes(`₿ ${amount}`));

const PAYEE_ACTION = /^(?:Change|Remove) the payment to (.*)$/;
const PAY = /^Pay (.*)$/;

async function harness({ openActivity = true, share, initiallyActive = null, seed = () => {}, blockReads = false, blockRemovals = false, blockCardReads = false, blockRegistryWrites = false, transact = null, faucet = null, newWallet = false, controlSendTransition = false, unlockStored = null, unusedStored = false, giftSecret = null, givenGifts = [], markStands = false, markGone = false, carriedGifts = [], lightning = {} } = {}) {
  const faucetOffers = { providers: faucet ? ["github"] : [], welcome: Boolean(faucet), amounts: faucet ? { welcome: 5, claim: 100 } : {}, status: faucet?.status ?? null };
  const stored = new Map();
  const sessionValues = new Map();
  const tabSession = { getItem: key => sessionValues.get(key) ?? null, setItem: (key, value) => sessionValues.set(key, value), removeItem: key => sessionValues.delete(key) };
  const faucetSubmissions = [], faucetRequests = [], faucetNavigations = [], faucetPages = [];
  let faucetPage;
  let faucetHook, realFaucetHook, heldFaucetLock = false, storedWallet = !newWallet;
  const faucetWaiters = new Set();
  const locks = {
    query: async () => ({ held: heldFaucetLock ? [{ name: faucetAttempts.FAUCET_SUBMISSION_LOCK, mode: "exclusive" }] : [] }),
    async request(name, options, operation) {
      assert.equal(name, faucetAttempts.FAUCET_SUBMISSION_LOCK);
      if (options.ifAvailable) {
        if (heldFaucetLock) return operation(null);
        heldFaucetLock = true;
        try { return await operation({ name }); }
        finally { heldFaucetLock = false; for (const wake of faucetWaiters) wake(); faucetWaiters.clear(); }
      }
      if (heldFaucetLock) await new Promise(resolve => faucetWaiters.add(resolve));
      return operation({ name });
    },
  };
  let readsBlocked = blockReads;
  let removalsBlocked = blockRemovals;
  let cardReadsBlocked = blockCardReads;
  let registryWritesBlocked = blockRegistryWrites;
  let queueWritesBlocked = false, removedGiftWritesBlocked = false;
  const storage = {
    getItem(key) {
      if (readsBlocked || (cardReadsBlocked && key.includes("glass_payees"))) throw new DOMException("Storage read blocked", "SecurityError");
      return stored.get(key) ?? null;
    },
    setItem(key, value) {
      if ((registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) || (queueWritesBlocked && key.includes("glass_queued")) || (removedGiftWritesBlocked && key.includes("glass_removed_gifts"))) {
        throw new DOMException("Storage write blocked", "QuotaExceededError");
      }
      stored.set(key, value);
    },
    removeItem(key) { if (removalsBlocked) throw new DOMException("Storage removal blocked", "SecurityError"); stored.delete(key); },
  };
  const metadata = createWalletMetadata({ storage, scope: ["app-test"], transact });
  const seeder = createWalletMetadata({ storage: { ...storage, getItem: key => stored.get(key) ?? null, setItem: (key, value) => stored.set(key, value) }, scope: ["app-test"] });
  seed({ stored, metadata: seeder, session: tabSession });
  // Fixtures may contain an unrelated saved namespace; seeding its payload
  // does not declare that it was this browser's last active wallet.
  for (const key of stored.keys()) if (key.startsWith("glass_wallet_metadata:v1:registry:")) stored.delete(key);
  if (initiallyActive) metadata.activate(initiallyActive);
  let finishOpen;
  const opening = new Promise(resolve => { finishOpen = resolve; });
  let issued = 0, faucetIssued = 0;
  const providerRequests = new Map();
  // The wallet's contacts, as its calls keep them.
  const book = { contacts: [], introductions: [], requested: [], sent: [], received: [] };
  const contactCalls = [];
  // Everything Copy has copied, in order.
  const copied = [];
  // Every request the stored wallet was asked about at a press, and held.
  const handedOut = [];
  const subscriptions = new Set();
  // Hold only the short Send-to-Activity transition. A pending wallet call
  // must not determine whether this timer exists.
  const sendTransitions = new Map();
  const appSetTimeout = (callback, delay, ...args) => {
    if (!controlSendTransition || delay !== 450) return setTimeout(callback, delay, ...args);
    const id = Symbol("Send transition");
    sendTransitions.set(id, () => callback(...args));
    return id;
  };
  const appClearTimeout = id => {
    if (!sendTransitions.delete(id)) clearTimeout(id);
  };
  const wallet = {
    metadata, cleanupMetadata: async () => { metadata.activate(metadata.identity); return metadata.cleanup(); }, DEMO_STARTING_BALANCE: 5, FAUCET: faucet ? "/faucet" : null,
    hasStoredWallet: () => storedWallet, hasTakenWallet: () => storedWallet && !unusedStored, stillUnused: async () => !markGone, settleUnusedHint: async () => markStands, unlockStored: unlockStored ?? (() => { if (unusedStored) assert.fail("a wallet still marked unused is not opened by the page"); return opening; }),
    storedIsOtherNetwork: () => false, storedIsUnreadable: () => false,
    createWallet: async () => { await opening; return true; },
    takeWallet: async () => { storedWallet = true; return true; },
    // The wallet's side of the claim tokens, as plain strings.
    faucetTokens: {
      owner: async () => "wallet",
      requests: async (issuer, provider, keys) => `ask:${provider}:${keys.length}`,
      finish: async (issuer, provider, keys) => keys.map(({ day }) => ({ day, token: `${provider}-${day}` })),
    },
    requireRequestHeld: async () => {},
    // As the adapter's: the stored wallet is asked at the press, and the
    // app told where it no longer holds the request.
    handOutRequest: async (request, start) => {
      await tick();
      if (!wallet.holds(request)) {
        for (const listener of subscriptions) listener({ type: "wallet_changed" });
        throw new Error("The saved wallet no longer holds this request's receiving address");
      }
      handedOut.push(request);
      start();
    },
    faucetRequest: async ({ provider = null, reuse = null } = {}) => {
      assert.ok(metadata.identity, "faucetRequest needs an active wallet");
      let value = `faucet-${metadata.identity}`;
      if (provider) {
        const key = JSON.stringify([metadata.bind().token, provider]);
        const { transfers } = await wallet.getHistory(Number.MAX_SAFE_INTEGER);
        const cached = providerRequests.get(key) ?? reuse;
        const paid = cached && transfers.some(transfer => transfer.direction === "INCOMING" && transfer.counterparty === cached);
        value = cached && cached !== value && !paid ? cached : `claim-${metadata.identity}-${++faucetIssued}`;
        providerRequests.set(key, value);
      }
      faucetRequests.push(value);
      return value;
    },
    // `giftSecret`: the one secret that reads as a gift's.
    pendingGifts: () => [], isGiftSecret: secret => giftSecret !== null && secret === giftSecret,
    giftStatus: async () => ({ status: "not_ready" }), givenHere: () => true, giftAddress: secret => `addr-${secret}`,
    // Gift rows the wallet carries that the browser has not written (`carriedGifts`).
    carriedGifts: () => carriedGifts,
    // Every gift claim started, by secret.
    claimed: [],
    claimGift: async (secret) => { wallet.claimed.push(secret); return { alreadyReceived: false }; },
    // No bridge or payout service on this network: Activity offers no withdrawal.
    withdrawals: { available: false },
    lightning: { available: false, quote: async () => 0, list: async () => [], ...lightning },
    getBalance: async () => { metadata.activate(metadata.identity); return { available: 5 }; },
    getHistory: async () => ({ transfers: [], requested: book.requested, sentRequests: book.sent, receivedRequests: book.received, contacts: book.contacts, introductions: book.introductions, publicationFailure: null }),
    backupError: () => null,
    storedMnemonic: async () => "alpha beta gamma",
    backupWords: async () => "alpha beta gamma",
    // How each request of this wallet's own stands, as its history says:
    // open, unless a test says otherwise (`requestStatusOf`).
    requestStatusOf: () => ({ received: 0, payments: [], pending: 0, status: "open" }),
    requestStatus: async (requests) => Object.fromEntries(requests.map(r => [r, wallet.requestStatusOf(r)])),
    // Which of these gift addresses the wallet's whole history paid
    // (`fundedGifts`, set by a test): none unless a test says so.
    fundedGifts: [],
    giftsFunded: async (addresses) => addresses.filter((address) => wallet.fundedGifts.includes(address)),
    pay: async () => {}, payMany: async () => {}, deliverPending: async () => {},
    subscribeEvents(listener) { subscriptions.add(listener); return () => subscriptions.delete(listener); },
    courier: () => ({ current: "https://courier.test", standard: "https://courier.test", known: [] }),
    createRequest: async (amount, memo) => `request-${metadata.identity}-${++issued}`,
    parseRequest: async request => ({ address: request, mailbox: `mailbox-of-${request}`, courier: "https://courier.test", card: !String(request).includes("anyamountrequest") }),
    takeIssuedRequest: async () => (await wallet.checkStored()).take(),
    storedOwner: async () => metadata.identity,
    // The request issued ahead, taken without another check of the owner.
    issuedAhead: () => `any-${metadata.identity}`,
    createLightningInvoice: async () => ({ encoded_invoice: `invoice-${metadata.identity}`, owner: metadata.identity }),
    // Whether the keyfile stored holds a request: every one, unless a test
    // says otherwise.
    holds: () => true,
    checkStored: async () => ({ owner: await wallet.storedOwner(), holds: request => wallet.holds(request), take: () => wallet.issuedAhead() }),
    contactBook: {
      shareCard: async () => false,
      setShareCard: async () => {},
      // Stands in for the wallet's decisions for a payment (`recipient`):
      // whom it goes to, the contact whose card names its mailbox, else the
      // one contact that sent a request to that mailbox, unless the wallet
      // marks it contested, and whom it can tell, that contact once it has
      // accepted, and whether a card can go: to no accepted contact.
      recipient: async request => {
        const mailboxOf = async text => (await Promise.resolve(wallet.parseRequest(text)).catch(() => null))?.mailbox;
        const mailbox = await mailboxOf(request);
        let payee = null;
        for (const c of book.contacts) if (!payee && await mailboxOf(c.card) === mailbox) payee = c;
        if (!payee) {
          const asking = [];
          for (const r of book.requested) if (r.from != null && await mailboxOf(r.request) === mailbox) asking.push(r);
          const askers = new Set(asking.map(r => r.from));
          if (askers.size === 1 && !asking.some(r => r.contested)) payee = book.contacts.find(c => askers.has(c.id)) ?? null;
        }
        const named = payee && { contact: payee.id, name: payee.name };
        return { payee: named, attribution: payee && !payee.pending ? named : null, attachable: !(payee && !payee.pending) };
      },
      publicCard: async () => { contactCalls.push({ name: "publicCard", args: [] }); return "tscsv1publiccard"; },
      rotatePublicCard: async () => { contactCalls.push({ name: "rotatePublicCard", args: [] }); return "tscsv1rotatedcard"; },
      add: async (name, card) => {
        contactCalls.push({ name: "add", args: [name, card] });
        const id = book.contacts.length + 1;
        book.contacts = [...book.contacts, { id, name, card, pending: true, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] }];
        return id;
      },
      rename: async (id, name) => {
        contactCalls.push({ name: "rename", args: [id, name] });
        book.contacts = book.contacts.map(c => c.id === id ? { ...c, name } : c);
      },
      acceptIntroduction: async (address, name) => {
        contactCalls.push({ name: "acceptIntroduction", args: [address, name] });
        const intro = book.introductions.find(i => i.mailbox === address);
        book.introductions = book.introductions.filter(i => i !== intro);
        book.contacts = [...book.contacts, { id: book.contacts.length + 1, name, card: intro.card, pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] }];
        return book.contacts.length;
      },
      // As the wallet checks it: exactly the requests named, or none at all.
      dismissIntroduction: async (address, hashes) => {
        contactCalls.push({ name: "dismissIntroduction", args: [address, hashes] });
        const intro = book.introductions.find(i => i.mailbox === address);
        const carried = intro?.requests.map(r => r.hash) ?? [];
        if (!intro || carried.length !== hashes.length || !carried.every(h => hashes.includes(h))) return false;
        book.introductions = book.introductions.filter(i => i !== intro);
        return true;
      },
      // As the wallet checks it: exactly the requests named, each settled.
      dismissSettledIntroduction: async (address, hashes) => {
        contactCalls.push({ name: "dismissSettledIntroduction", args: [address, hashes] });
        const intro = book.introductions.find(i => i.mailbox === address);
        const carried = intro?.requests.map(r => r.hash) ?? [];
        if (!intro || carried.length !== hashes.length || !carried.every(h => hashes.includes(h)) || !intro.requests.every(r => r.settled)) return false;
        book.introductions = book.introductions.filter(i => i !== intro);
        return true;
      },
      sendRequest: async (id, amount, memo) => {
        contactCalls.push({ name: "sendRequest", args: [id, amount, memo] });
        const sent = { request: `sent-${id}-${amount}`, hash: `hash-${id}-${amount}`, amount: amount ? Number(amount) : null, memo: memo || null };
        book.contacts = book.contacts.map(c => c.id === id ? { ...c, requests: [...c.requests, sent] } : c);
        book.sent = [...book.sent, { contact: id, contact_name: book.contacts.find(c => c.id === id)?.name ?? null, ...sent, address: sent.request, created: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
        return sent;
      },
      cancelRequest: async (id, hash) => {
        contactCalls.push({ name: "cancelRequest", args: [id, hash] });
        // `book.cancelFailure`: the wallet refuses, or its courier is out of reach.
        if (book.cancelFailure) throw book.cancelFailure;
        book.sent = book.sent.map(r => r.hash === hash ? { ...r, state: "cancelled" } : r);
      },
      dismissRequest: async hash => {
        contactCalls.push({ name: "dismissRequest", args: [hash] });
        book.requested = book.requested.filter(r => r.hash !== hash);
        book.received = book.received.map(r => r.hash === hash ? { ...r, state: "dismissed" } : r);
      },
      setCourier: async (id, courier) => {
        contactCalls.push({ name: "setCourier", args: [id, courier] });
        book.contacts = book.contacts.map(c => c.id === id ? { ...c, courier: courier ?? null } : c);
      },
    },
  };
  // The wallet open, as the app's view tokens name it (wallet-view.js): the
  // identity the metadata is active for, and the copy of it (`copy`, which
  // `replaceCopy` moves on, as another tab's restore of the same words or
  // import of its file does). The module the app is given is `wallet` with
  // every wallet-scoped call bound, as client-wallet.js binds it: it takes
  // a view first and runs only while that view is the wallet open, else it
  // is refused (`walletChanged`) and the call is never made. Listings come
  // with the view they were read under.
  let copy = 1;
  const currentView = () => makeView(metadata.identity ?? "no-wallet", `copy-${copy}`, metadata.generation);
  // Each bound call made, by name, and whether its view held.
  const boundCalls = [];
  const bind = (target, name) => async (view, ...args) => {
    requireView(view);
    const held = sameView(view, currentView());
    boundCalls.push({ name, held });
    if (!held) throw walletChanged();
    return target()[name](...args);
  };
  // A listing's view is minted as its turn reads it: after the read, which
  // may activate the metadata (a turn's start does).
  const listing = (target, name, viewed = (answer, view) => ({ ...answer, view })) => async (...args) => {
    const answer = await target()[name](...args);
    return viewed(answer, currentView());
  };
  const BOUND = new Set(["pay", "payMany", "giveGift", "retryPublication", "setCourier", "createRequest", "prepareHandoff", "shareHandoff", "importProof", "saveKeyfile", "backupWords", "requestStatus", "claimGift", "giftsFunded"]);
  const boundTo = (target, bound, listed = {}) => new Proxy({}, {
    get: (_, name) => bound.has(name) ? bind(target, name) : name in listed ? listed[name] : target()[name],
    has: (_, name) => name in target(),
    ownKeys: () => Reflect.ownKeys(target()),
    getOwnPropertyDescriptor: (_, name) => (name in target() ? { configurable: true, enumerable: true, writable: true, value: undefined } : undefined),
  });
  const contactBook = boundTo(() => wallet.contactBook, new Set(["publicCard", "rotatePublicCard", "add", "rename", "acceptIntroduction", "dismissIntroduction", "dismissSettledIntroduction", "sendRequest", "cancelRequest", "dismissRequest", "shareCard", "setShareCard", "newCard", "setCourier"]), {
    recipient: async (view, request) => ({ ...(await bind(() => wallet.contactBook, "recipient")(view, request)), view }),
    list: listing(() => wallet.contactBook, "list"),
  });
  const withdrawals = boundTo(() => wallet.withdrawals, new Set(["addressUsed", "tokens", "withdraw", "list", "states", "used"]), {
    status: listing(() => wallet.withdrawals, "status", (answer, view) => ({ ...answer, owner: view.identity, view })),
  });
  const faucetTokens = boundTo(() => wallet.faucetTokens, new Set(["owner", "requests", "finish"]));
  // A payment reaches the wallet as the intent its slide confirmed
  // (payment-intent.js). The tests' `pay` and `payMany` hear it as the
  // calls before intents took it: the request, the amount and options,
  // `tellSender` where it tells someone, `attachCard`, and `intent` where
  // the id is a queued send's rather than a fresh one (32 hex digits); the
  // intent itself is `reviewed`.
  const fresh = (id) => /^[0-9a-f]{32}$/.test(id);
  const asBefore = (intent) => ({
    to: intent.to, amount: intent.amount, ...(fresh(intent.id) ? {} : { intent: intent.id }),
    ...(intent.disclosure.tell !== null ? { tellSender: true } : {}), attachCard: intent.disclosure.attach,
  });
  const paying = {
    pay: async (view, intent, options = {}) => bind(() => ({ pay: (...args) => wallet.pay(...args) }), "pay")(view, intent.to, intent.amount, {
      ...options, tellSender: intent.disclosure.tell !== null, attachCard: intent.disclosure.attach, ...(fresh(intent.id) ? {} : { intent: intent.id }),
      ...(intent.requireUnpaid ? { requireUnpaid: true } : {}), reviewed: intent,
    }),
    payMany: async (view, intents, options = {}) => bind(() => ({ payMany: (...args) => wallet.payMany(...args) }), "payMany")(view, intents.map(asBefore), { ...options, reviewed: intents }),
  };
  const boundWallet = new Proxy({}, {
    get: (_, name) => name in paying ? paying[name] : BOUND.has(name) ? bind(() => wallet, name)
      : name === "contactBook" ? contactBook : name === "withdrawals" ? withdrawals : name === "faucetTokens" ? faucetTokens
      : name === "getHistory" || name === "getBalance" ? listing(() => wallet, name)
      : wallet[name],
    has: (_, name) => name in wallet,
    ownKeys: () => [...new Set([...Reflect.ownKeys(wallet), ...BOUND])],
    getOwnPropertyDescriptor: (_, name) => ({ configurable: true, enumerable: true, writable: true, value: undefined }),
  });
  const tabs = ["Activity", "Send", "Request"].map(label => ({ label, value: label.toLowerCase() }));
  const context = {
    module: { exports: {} }, h: React.createElement, React,
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { share, userAgent: "Test", storage: { persist: async () => false }, ...(faucet ? { locks } : {}) }, localStorage: storage,
    sessionStorage: tabSession, AbortController,
    matchMedia: () => ({ matches: false }), URL, URLSearchParams, setTimeout: appSetTimeout, clearTimeout: appClearTimeout, setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    addEventListener: window.addEventListener.bind(window), removeEventListener: window.removeEventListener.bind(window),
    fetch: async () => ({ json: async () => ({ USD: 100 }) }),
    ResizeObserver: class { observe() {} disconnect() {} },
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "./contact-book.js") return require("../client/src/contact-book.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./payment-intent.js") return require("../client/src/payment-intent.js");
      if (name === "./contact-requests.js") return require("../client/src/contact-requests.js");
      if (name === "motion/react") return { AnimatePresence: wrapper, MotionConfig: wrapper, motion,
        useReducedMotion: () => true, useIsPresent: () => true, useAnimate: () => [React.useRef(null), () => {}] };
      if (name.includes("client-wallet")) return boundWallet;
      // `givenGifts`: the gift records stored in this browser, as the test changes them.
      if (name.includes("given-gifts")) return { createGivenGiftStore: () => ({
        list: () => givenGifts, handlesStorageEvent: () => false,
        // Saved before a gift is paid.
        add: (gift) => { const saved = { ...gift, id: `gift-${givenGifts.length + 1}` }; givenGifts.push(saved); return saved; },
        advance: (id, status) => {
          const gift = givenGifts.find((entry) => entry.id === id);
          const statuses = ["not_ready", "ready", "claimed"];
          if (gift && statuses.indexOf(status) > statuses.indexOf(gift.status)) gift.status = status;
        },
        remove: (id) => {
          if (givenGifts.removeFails) throw new DOMException("Storage write blocked", "QuotaExceededError");
          const at = givenGifts.findIndex((g) => g.id === id); if (at >= 0) givenGifts.splice(at, 1);
        },
      }) };
      if (name.includes("captcha")) return {
        GATED: true, CAPTCHA: faucet ? "/create" : null, askCreate: async () => null,
        welcome: async request => { faucetSubmissions.push(request); return faucet?.submit?.(request) ?? "new"; },
        retryWelcome: async request => { faucetSubmissions.push(request); return faucet?.submit?.(request) ?? "new"; },
      };
      if (name === "./login.jsx" && (newWallet || unusedStored || markStands)) return { Login: ({ onCreate }) => React.createElement("button", { onClick: () => onCreate() }, "Create new wallet") };
      if (name === "./faucet.jsx") return {
        // One object, as the real hook's state is: the faucet hook's
        // effects follow its status and providers.
        useFaucetOffers: () => faucetOffers,
        FaucetPane: () => null, faucetLine: () => "", faucetPays: () => "", useFaucetStalled() {},
      };
      if (name === "./use-faucet-asks.js" && faucet) return { useFaucetAsks: args => { faucetHook = realFaucetHook(args); return faucetHook; } };
      if (name === "./use-faucet-asks.js") return { useFaucetAsks: () => ({
        ask: null, welcomed: null, busy: false, coordinationAvailable: false,
        onAsk: async () => {}, notice: null, dismissNotice() {},
      }) };
      if (name === "./use-faucet-tab.js") return { useFaucetTab: props => { faucetPage = props; return { open: () => { faucetPages.push(props); return !faucet?.blocked; }, error: null, dismiss() {} }; } };
      if (name.includes("metrics")) return { milestone() {} };
      if (name.includes("qr-draw")) return { qrShield: () => ({}), drawQr: (text, size, canvas) => ({ canvas, count: 1 }), drawn: () => true };
      if (name.includes("press-depth")) return {
        PressDepth: ({ children, onClick, disabled, className, ...props }) => React.createElement("button", { onClick, disabled, className, "aria-label": props["aria-label"], "aria-current": props["aria-current"], "aria-pressed": props["aria-pressed"] }, children),
        usePressDepth: () => ({ pressed: false, origin: null, bind: {}, ref() {} }), PRESS: {},
      };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef, trailing, readOnly, hint }) => React.createElement("label", null,
        React.createElement("input", { "aria-label": label, value, ref: inputRef, readOnly, onChange: event => onChange?.(event.target.value) }), trailing, hint && React.createElement("span", null, hint)) };
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy(text) { copied.push(text); }, status: "" }) };
      if (name.endsWith("/modal")) return { Modal: ({ children, title, closeLabel, onClose }) => React.createElement("section", { role: "dialog", "aria-label": title },
        React.createElement("button", { "aria-label": closeLabel, onClick: onClose }), children) };
      if (name.includes("popover")) return { Popover: ({ open, onOpenChange, trigger, children }) => React.createElement(React.Fragment, null,
        trigger && React.cloneElement(trigger, { onClick: () => onOpenChange(!open) }), open ? React.createElement("section", null, children) : null) };
      if (name.includes("collapsible-banner")) return { CollapsibleBanner: ({ title, description, action, onDismiss, dismissLabel, dismissible = true }) => React.createElement("section", { role: "alert" }, title, description, action,
        dismissible && onDismiss && React.createElement("button", { onClick: onDismiss }, dismissLabel ?? "Dismiss notice")) };
      if (name.includes("segmented-control")) return { SegmentedControl: () => null };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel }) => {
        const [confirmed, setConfirmed] = React.useState(false);
        return React.createElement("button", {
          "aria-label": label,
          "data-confirmed-label": confirmed ? confirmedLabel : undefined,
          onClick: () => { if (onConfirm() !== false) setConfirmed(true); },
        }, confirmed ? confirmedLabel : label);
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Fade: element("div"), Slide: element("div"), Swap: element("span"), Collapse: wrapper, Pane: element("div") };
      if (name === "./shell.jsx") return {
        ...shellActions(React), TABS: tabs, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {},
        WalletFrame: ({ balance, top, foot, children, onSelect }) => React.createElement("main", null, balance, top, children, foot,
          React.createElement("nav", null, tabs.map(tab => React.createElement("button", { key: tab.value, onClick: () => onSelect(tab.value) }, tab.label)))),
        ActivityLayout: ({ history, foot }) => React.createElement("section", null, history, foot),
        GetCoinsLink: ({ onClick }) => React.createElement("button", { onClick }, "Get coins"),
        ActivityBalance: ({ balance, action }) => React.createElement("p", { "data-activity-balance": "" }, `Balance ${balance}`, action),
        Balance: ({ balance }) => React.createElement("p", null, `Balance ${balance}`, action),
        NoTransactions: () => React.createElement("p", null, "No transactions yet"),
        EmptyState: ({ children }) => React.createElement("p", null, children),
        ActivityFoot: ({ withdraw, more }) => React.createElement(React.Fragment, null, more, withdraw), HISTORY_ICON: "", ExplorerLink: () => null, EXPLORE_ICON: "",
        BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"), WithdrawButton: ({ onClick }) => React.createElement("button", { onClick }, "Withdraw"),
      };
      if (name === "./mnemonic-input.jsx") return { MnemonicInput: ({ words }) => React.createElement("ol", null, words.map((word, i) => React.createElement("li", { key: i }, word))) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./request-history.js") return require("../client/src/request-history.js");
      if (name === "./faucet-history.js") return require("../client/src/faucet-history.js");
      if (name === "./faucet-asks.js") return require("../client/src/faucet-asks.js");
      if (name === "./faucet-attempts.js") return faucetAttempts;
      if (name === "./faucet-tab.js") return faucetTab;
      if (name === "./get-coins.js") return { createFaucetActions, createTokenStore, inspectFaucetPayment: async request => {
        if (!faucet?.inspect) throw new Error("Faucet status unavailable");
        return faucet.inspect(request);
      } };
      if (name === "./use-request-payments.js") return require("../client/src/use-request-payments.js");
      if (name === "./wallet-metadata.js") return require("../client/src/wallet-metadata.js");
      return {};
    },
  };
  if (faucet) {
    const hookContext = { ...context, module: { exports: {} } };
    vm.runInNewContext(faucetHookCode, hookContext);
    realFaucetHook = hookContext.module.exports.useFaucetAsks;
  }
  vm.runInNewContext(code, context);
  const host = document.createElement("div"); document.body.append(host);
  const root = createRoot(host);
  let commits = 0;
  await act(async () => { root.render(React.createElement(React.Profiler, { id: "wallet", onRender: () => { commits++; } }, React.createElement(context.module.exports.App))); await tick(); });
  const app = {
    host, metadata, stored, wallet, book, commits: () => commits, contactCalls, issued: () => issued, copied, handedOut, boundCalls,
    // Another copy of the same wallet takes this one's place (another tab
    // restored its words or imported its file): the identity stays, every
    // view read before names a wallet no longer open.
    replaceCopy() { copy++; },
    view: () => currentView(),
    faucetSubmissions, faucetRequests, faucetNavigations, faucetPages,
    // The faucet page's bridge: where a sign-in it is handed would open.
    faucetNavigate: url => { faucetNavigations.push(url); }, faucetPage: () => faucetPage, session: tabSession, faucetState: () => faucetHook,
    // A kept payment's row opens its Edit ("Change the payment to …") and
    // Remove ("Remove the payment to …"): until it is opened, the row stands
    // for them, and clicking one opens the row first.
    // Send's first payee: a contact's row opens its Send ("Send to …"),
    // Request and Edit; another payee: a tap ("Pay …") picks it at once.
    // "Pay …" stands for either.
    button(label) {
      const find = (name) => [...host.querySelectorAll("button")].find(button => button.getAttribute("aria-label") === name || button.textContent === name);
      const pay = typeof label === "string" && label.match(PAY);
      return find(label)
        ?? (PAYEE_ACTION.test(label) ? find(`Payment to ${label.match(PAYEE_ACTION)[1]}`) : undefined)
        ?? (pay ? find(`Send to ${pay[1]}`) ?? [...host.querySelectorAll("button[aria-expanded]")].find(button => button.getAttribute("aria-label") === pay[1]) : undefined);
    },
    card() { return host.querySelector('[role="group"][aria-label^="Requested amount,"]') ?? undefined; },
    // A wallet event arrives and `label` is pressed before React has
    // rendered what the event changes.
    async pressAsEventArrives(label, event) {
      const button = this.button(label); assert.ok(button, `button ${label}`);
      await act(async () => { for (const listener of subscriptions) listener(event); button.click(); await tick(); });
    },
    // `label` is pressed, and a wallet event arrives, after `between`,
    // before React has rendered what the press set.
    async pressThenEvent(label, between, event) {
      const button = this.button(label); assert.ok(button, `button ${label}`);
      await act(async () => {
        button.click(); await tick();
        between();
        for (const listener of subscriptions) listener(event);
        await new Promise(resolve => setTimeout(resolve, 310)); await tick();
      });
    },
    // Opens the history row (its tap target) that shows `text`.
    async expand(text) { await this.click([...host.querySelectorAll("button[aria-expanded]")].find(button => button.textContent.includes(text))); },
    amountKey(key) { return typeAmount(host, key); },
    async click(label) {
      if (typeof label === "string" && PAY.test(label) && this.button("Contact") && !this.button("Close contact picker")) await this.click("Contact");
      if (typeof label === "string" && PAYEE_ACTION.test(label) && this.button(label)?.getAttribute("aria-label") !== label) await this.click(`Payment to ${label.match(PAYEE_ACTION)[1]}`);
      if (typeof label === "string" && PAY.test(label) && this.button(label)?.hasAttribute("aria-expanded")) await this.click(this.button(label));
      const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); }); },
    async activate(identity) { await act(async () => { metadata.activate(identity); finishOpen(); await tick(); }); },
    async fill(label, value) {
      const input = host.querySelector(`input[aria-label="${label}"], textarea[aria-label="${label}"]`); assert.ok(input, `input ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // Manual entry is available alongside the contact list.
    async payTo(value) { if (!this.button("Enter payment request")) await this.click("Scan"); await this.click("Enter payment request"); await this.fill(wallet.withdrawals.available ? "Request or address" : "Payment request", value); await this.click("Done"); },
    pendingSendTransitions: () => sendTransitions.size,
    async finishSendTransition() {
      await act(async () => {
        for (const [id, callback] of [...sendTransitions]) {
          sendTransitions.delete(id);
          callback();
        }
        await tick();
      });
    },
    async emit(event = { type: "balance_update" }, delay = 310) {
      await act(async () => {
        for (const listener of subscriptions) listener(event);
        await new Promise(resolve => setTimeout(resolve, delay));
        await tick();
      });
    },
    recover() { readsBlocked = false; removalsBlocked = false; cardReadsBlocked = false; registryWritesBlocked = false; queueWritesBlocked = false; },
    blockQueueWrites() { queueWritesBlocked = true; },
    blockRemovedGiftWrites(blocked = true) { removedGiftWritesBlocked = blocked; },
    block() { readsBlocked = true; removalsBlocked = true; },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    async close() { finishOpen(); await act(async () => { root.unmount(); await tick(); }); host.remove(); },
  };
  if (openActivity && app.button("Activity")) await app.click("Activity");
  return app;
}

test("real App: the wallet opens on Send with its balance above the keypad", async () => {
  const app = await harness({ openActivity: false });
  try {
    const balance = app.host.querySelector("[data-activity-balance]");
    const keypad = app.host.querySelector('[aria-label="Number pad"]');
    assert.ok(app.button("Gift"));
    assert.ok(balance.compareDocumentPosition(keypad) & window.Node.DOCUMENT_POSITION_FOLLOWING);
  } finally { await app.close(); }
});

test("real App: identity activation hydrates its stored requests and selected QR without overwriting it", async () => {
  const selected = request("selected", "NEW WALLET REQUEST");
  const app = await harness({ seed({ metadata }) {
    metadata.activate("new-wallet");
    metadata.setItem("glass_requests", JSON.stringify([selected]));
    metadata.setItem("glass_shown_request", JSON.stringify(selected.request));
  } });
  try {
    assert.doesNotMatch(app.host.textContent, /NEW WALLET REQUEST/);
    await app.activate("new-wallet");
    assert.match(app.host.textContent, /NEW WALLET REQUEST/);
    assert.equal(app.metadata.getItem("glass_shown_request"), '"selected"');
    await app.click("Request");
    assert.match(app.card().getAttribute("aria-label"), /any amount/);
    await app.click("Activity"); await app.expand("NEW WALLET REQUEST"); await app.click("Show this request");
    assert.match(app.card().getAttribute("aria-label"), /₿ 7, NEW WALLET REQUEST/);
    assert.equal(app.metadata.getItem("glass_shown_request"), '"selected"');
  } finally { await app.close(); }
});

test("real App: Withdraw with one rail opens its page inside the Activity card", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: payoutRails });
  try {
    await app.activate("wallet-a");
    const card = app.button("Withdraw").closest("[data-card]");
    await app.click("Withdraw");
    assert.match(card.textContent, /Withdraw to Lightning/);
    assert.equal(app.button("Back to Bitcoin or Lightning"), undefined, "one rail leaves nothing to go back to");
    assert.equal(card.querySelector('[aria-label="QR scanner"]'), null);
    const field = card.querySelector("textarea");
    assert.equal(field?.rows, 2);
    assert.match(field.closest("label").textContent, /Invoice or name@domain/);
    assert.ok(card.contains(app.button("Paste")));
    assert.equal(app.button("Done").disabled, true);
    await act(async () => { field.focus(); await tick(); });
    assert.ok(card.contains(app.button("Click to scan")), "focusing the field keeps the scan box in place");
    await app.click("Click to scan");
    await act(async () => { field.focus(); await tick(); });
    assert.ok(card.querySelector('[aria-label="QR scanner"]'));
    // The rail's page is where Withdraw opens, so its close control closes
    // the flow in one press: there is no chooser of one tile to pass.
    assert.equal(app.button("Return to Withdraw"), undefined);
    await app.click("Close withdrawal");
    assert.ok(card.contains(app.button("Withdraw")), "back to history");
    assert.equal(card.querySelector("textarea"), null);
    assert.equal(card.querySelector('[aria-label="QR scanner"]'), null);
    // From the review it returns to the rail's page, then closes.
    await app.click("Withdraw");
    await enterDestination(app, card, "lntbs1amountless");
    assert.equal(card.querySelector("textarea"), null, "on to the review");
    await app.click("Return to Withdraw");
    assert.equal(card.querySelector("h1").textContent, "Withdraw to Lightning", "the rail's page, not a chooser");
    assert.equal(card.querySelector("textarea")?.value, "", "the destination typed is cleared");
    assert.ok(app.button("Close withdrawal"));
    await app.click("Close withdrawal");
    assert.ok(card.contains(app.button("Withdraw")), "back to history");
    assert.equal(card.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("real App: Withdraw with two rails asks which first", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: { available: true } });
  try {
    app.wallet.withdrawals.available = true;
    await app.activate("wallet-a");
    const card = app.button("Withdraw").closest("[data-card]");
    await app.click("Withdraw");
    assert.equal(card.querySelector('[aria-label="QR scanner"]'), null, "no camera before a rail is chosen");
    assert.equal(card.querySelector("textarea"), null);
    const tile = name => [...card.querySelectorAll("button")].find(button => button.textContent.startsWith(name));
    await app.click(tile("Bitcoin"));
    assert.match(card.textContent, /Withdraw to Bitcoin/);
    assert.equal(card.querySelector('[aria-label="QR scanner"]'), null);
    await app.click("Click to scan");
    assert.ok(card.querySelector('[aria-label="QR scanner"]'));
    assert.match(card.querySelector("textarea").closest("label").textContent, /Bitcoin address/);
    assert.equal(app.button("Back to Bitcoin or Lightning"), undefined);
    await app.click("Return to Withdraw");
    assert.equal(card.querySelector("textarea"), null);
    await app.click(tile("Lightning"));
    assert.match(card.textContent, /Withdraw to Lightning/);
    assert.equal(card.querySelector('[aria-label="QR scanner"]'), null);
    assert.ok(card.contains(app.button("Click to scan")));
    assert.match(card.querySelector("textarea").closest("label").textContent, /Invoice or name@domain/);
    await app.click("Return to Withdraw");
    assert.equal(card.querySelector("h1").textContent, "Withdraw");
    assert.equal(card.querySelector("textarea"), null);
    await app.click("Close withdrawal");
    assert.ok(card.contains(app.button("Withdraw")));
  } finally { await app.close(); }
});

test("real App: each Withdraw tile says whether a fee comes out of the amount", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: { available: true } });
  try {
    app.wallet.withdrawals.available = true;
    await app.activate("wallet-a");
    const card = app.button("Withdraw").closest("[data-card]");
    await app.click("Withdraw");
    const tile = name => [...card.querySelectorAll("button")].find(button => button.textContent.startsWith(name));
    const lines = name => [...tile(name).querySelectorAll("span.text-\\[12px\\]")].map(line => line.textContent);
    assert.deepEqual(lines("Bitcoin"), ["To a Bitcoin address", "Network fee taken from the amount"]);
    assert.deepEqual(lines("Lightning"), ["To an invoice or name@domain", "Routing fee shown before you pay"]);
  } finally { await app.close(); }
});

// The Lightning payout service and the bridge, as a rail's page reads them.
const payoutRails = {
  available: true,
  invoice: async value => ({ invoice: value.toLowerCase(), expires_at: Math.floor(Date.now() / 1000) + 3_600 }),
  address: async () => assert.fail("no Lightning address is resolved"),
  terms: async () => ({ network: "signet", min_sats: 1, max_sats: 100, fee_limit_sats: 10, retry_secs: 600, courier: "https://courier.test" }),
};
const bridgeRail = {
  available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
  owner: async () => "wallet-a", states: async () => [], list: async () => [],
  status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
};
// Types `value` into the rail's field and presses Done.
async function enterDestination(app, card, value) {
  const field = card.querySelector("textarea");
  await act(async () => {
    field.focus();
    Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set.call(field, value);
    field.dispatchEvent(new window.Event("input", { bubbles: true }));
    await tick();
  });
  await app.click("Done");
}

test("real App: a Lightning invoice on the Bitcoin page warns and offers Lightning", async () => {
  const invoices = [];
  // The payout service's first answer waits, so the page can be seen
  // while it reads.
  let answer;
  const answered = new Promise(resolve => { answer = resolve; });
  const app = await harness({ initiallyActive: "wallet-a", lightning: { ...payoutRails, invoice: async (value, network) => {
    invoices.push(value);
    if (invoices.length === 1) await answered;
    return payoutRails.invoice(value, network);
  } } });
  try {
    Object.assign(app.wallet.withdrawals, bridgeRail);
    await app.activate("wallet-a");
    const card = app.button("Withdraw").closest("[data-card]");
    await app.click("Withdraw");
    await app.click([...card.querySelectorAll("button")].find(button => button.textContent.startsWith("Bitcoin")));
    await enterDestination(app, card, "lntbs1amountless");
    assert.match(card.querySelector('[role="alert"]').textContent, /That is a Lightning invoice, not a Bitcoin address/);
    assert.deepEqual(invoices, [], "nothing is asked of the payout service until Lightning is chosen");
    assert.match(card.textContent, /Withdraw to Bitcoin/);
    assert.ok(card.querySelector("textarea"), "the page stays, field shown");
    assert.equal(card.querySelector('[aria-label="QR scanner"]'), null);
    // Editing the field takes the warning away.
    await enterDestination(app, card, "lntbs1amountless");
    await act(async () => {
      const field = card.querySelector("textarea");
      Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value").set.call(field, "lntbs1amountles");
      field.dispatchEvent(new window.Event("input", { bubbles: true }));
      await tick();
    });
    assert.equal(app.button("Withdraw to Lightning"), undefined);
    await enterDestination(app, card, "lntbs1amountless");
    await app.click("Withdraw to Lightning");
    assert.deepEqual(invoices, ["lntbs1amountless"]);
    assert.match(card.textContent, /Withdraw to Lightning/, "the page is Lightning's while the invoice is read");
    assert.match(card.querySelector("textarea").closest("label").textContent, /Invoice or name@domain/);
    assert.equal(card.querySelector('[role="alert"]'), null);
    await app.settle(() => answer());
    assert.equal(card.querySelector("textarea"), null, "on to the review");
    assert.match(app.host.textContent, /Lightning ·/);
    assert.equal(app.button("Cancel the payment"), undefined);
    await app.click("Return to Withdraw");
    assert.equal(card.querySelector("h1").textContent, "Withdraw");
    assert.equal(card.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("real App: a Bitcoin address on the Lightning page warns and offers Bitcoin", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: payoutRails });
  try {
    Object.assign(app.wallet.withdrawals, bridgeRail, { addressUsed: async () => assert.fail("nothing is asked of the bridge until Bitcoin is chosen") });
    await app.activate("wallet-a");
    const card = app.button("Withdraw").closest("[data-card]");
    await app.click("Withdraw");
    await app.click([...card.querySelectorAll("button")].find(button => button.textContent.startsWith("Lightning")));
    await enterDestination(app, card, "bitcoin-destination");
    assert.match(card.querySelector('[role="alert"]').textContent, /That is a Bitcoin address, not a Lightning invoice or address/);
    app.wallet.withdrawals.addressUsed = async () => false;
    await app.click("Withdraw to Bitcoin");
    assert.equal(card.querySelector("textarea"), null, "on to the review");
    assert.ok(app.button("Slide to withdraw"));
    assert.equal(app.button("Cancel the payment"), undefined);
    await app.click("Return to Withdraw");
    assert.equal(card.querySelector("h1").textContent, "Withdraw");
    assert.equal(card.querySelector("textarea"), null);
  } finally { await app.close(); }
});

test("real App: with one rail its page reads its destination as before", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: payoutRails });
  try {
    await app.activate("wallet-a");
    const card = app.button("Withdraw").closest("[data-card]");
    await app.click("Withdraw");
    await enterDestination(app, card, "lntbs1amountless");
    assert.equal(card.querySelector("textarea"), null, "on to the review");
    assert.match(app.host.textContent, /Lightning ·/);
  } finally { await app.close(); }
});

test("real App: polls an existing Lightning payment with new payouts disabled", async () => {
  const payment = { state: "sending" };
  let refreshedView;
  const app = await harness({ initiallyActive: "wallet-a", lightning: {
    async list(view, refresh) {
      if (refresh) {
        refreshedView = view;
        return [{ state: "paid" }];
      }
      return [payment];
    },
  } });
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.deepEqual(refreshedView, app.view());
    assert.equal(app.wallet.lightning.available, false);
  } finally { await app.close(); }
});

test("real App: Copy reuses the QR request and zero returns to Any amount", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.equal(app.host.querySelector("textarea"), null);
    assert.match(app.host.textContent, /Any amount/);
    await app.click("Copy link");
    const any = app.copied.at(-1);
    assert.match(any, /any-wallet-a/);
    await app.click("Add amount"); await app.amountKey("5"); await app.click("Done"); await app.click("Copy link");
    const fixed = app.copied.at(-1);
    assert.notEqual(fixed, any);
    await app.click("Copy link");
    assert.equal(app.copied.at(-1), fixed);
    assert.equal(app.issued(), 1);
    await app.click("Edit amount"); await app.amountKey("Delete"); await app.click("Done"); await app.click("Copy link");
    assert.equal(app.copied.at(-1), any);
    assert.equal(app.issued(), 1);
  } finally { await app.close(); }
});

test("real App: Request shows no address until the wallet stored here is verified to have issued it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  // What the Request screen offers to copy: the address on show, if any.
  const offered = async () => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    // Opened while the check is pending: no address is on show.
    let verify;
    app.wallet.storedOwner = () => new Promise(resolve => { verify = resolve; });
    await app.click("Request");
    assert.equal(await offered(), null);
    await app.settle(() => verify("wallet-a"));
    assert.match(await offered(), /any-wallet-a/);

    // Opened again with the same wallet stored: the request held is shown
    // again, and no other is taken.
    let taken = 0;
    app.wallet.issuedAhead = () => { taken++; return "issued-by-wallet-b"; };
    app.wallet.storedOwner = async () => "wallet-a";
    await app.click("Activity"); await app.click("Request");
    assert.equal(taken, 0);
    assert.match(await offered(), /any-wallet-a/);

    // Another tab has replaced the wallet, and nothing has told this one.
    // The request held is the replaced wallet's: it is not shown again.
    app.wallet.storedOwner = async () => "wallet-b";
    await app.click("Activity"); await app.click("Request");
    assert.equal(taken, 1);
    assert.match(await offered(), /issued-by-wallet-b/);

    // A stored wallet that cannot be verified shows no address at all, held
    // or issued ahead.
    app.wallet.storedOwner = async () => null;
    app.wallet.issuedAhead = () => null;
    await app.click("Activity"); await app.click("Request");
    assert.equal(await offered(), null);
  } finally { await app.close(); }
});

test("real App: a saved request picked to show waits on the wallet that saved it being the one stored", async () => {
  const selected = request("selected", "SAVED BY WALLET A");
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([selected]));
    metadata.setItem("glass_shown_request", JSON.stringify(selected.request));
  } });
  const offered = async () => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    // While the check is pending the saved request is not on show.
    let verify;
    app.wallet.storedOwner = () => new Promise(resolve => { verify = resolve; });
    await app.expand("SAVED BY WALLET A"); await app.click("Show this request");
    assert.equal(await offered(), null);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);

    // Another tab has replaced the wallet with b, and nothing has told this
    // tab, whose saved list is still a's: the request a saved is not shown.
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.settle(() => verify("wallet-b"));
    assert.match(await offered(), /issued-by-wallet-b/);
    assert.doesNotMatch(app.copied.join(" "), /selected/);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);

    // With a verified to be stored, it is.
    app.wallet.storedOwner = async () => "wallet-a";
    await app.click("Activity"); await app.expand("SAVED BY WALLET A"); await app.click("Show this request");
    assert.match(await offered(), /selected/);
    assert.match(app.card().getAttribute("aria-label"), /SAVED BY WALLET A/);

    // The owner and the request come from one check. Here that check finds
    // b, where a second look at the stored wallet would find a again: what
    // shows is b's request, and a's saved request stays hidden.
    app.wallet.checkStored = async () => ({ owner: "wallet-b", holds: () => true, take: () => "issued-by-wallet-b" });
    app.wallet.storedOwner = async () => "wallet-a";
    app.wallet.takeIssuedRequest = async () => "issued-by-wallet-a";
    await app.click("Activity"); await app.expand("SAVED BY WALLET A"); await app.click("Show this request");
    assert.match(await offered(), /issued-by-wallet-b/);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);
  } finally { await app.close(); }
});

test("real App: Copy pressed as a wallet change arrives, before it is rendered, hands out nothing", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Copy link");
    assert.equal(app.copied.length, 1);
    assert.match(app.copied[0], /any-wallet-a/);
    await app.pressAsEventArrives("Copy link", { type: "wallet_changed" });
    assert.equal(app.copied.length, 1);
    // The same wallet is verified again, and its request is offered again.
    await app.emit({ type: "wallet_reloaded" });
    await app.click("Copy link");
    assert.equal(app.copied.length, 2);
    assert.match(app.copied[1], /any-wallet-a/);
  } finally { await app.close(); }
});

test("real App: a request selected and not yet rendered is checked when the wallet changes", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    // Request selects the wallet's address. Before that is rendered, another
    // tab restores an older file of the same wallet, which lacks it.
    await app.pressThenEvent("Request", () => {
      app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => false, take: () => null });
    }, { type: "wallet_changed" });
    await app.click("Copy link");
    assert.doesNotMatch(app.copied.join(" "), /any-wallet-a/);
  } finally { await app.close(); }
});

test("real App: Copy asks the stored wallet at the press, whatever this tab has heard", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Copy link");
    assert.match(app.copied.at(-1), /any-wallet-a/);
    assert.deepEqual(app.handedOut, ["any-wallet-a"]);
    // Another tab restores a file that lacks the address, and nothing tells
    // this tab: the request is still on screen. Copy hands out nothing, and
    // Request checks again.
    app.wallet.holds = () => false;
    app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => false, take: () => "issued-after-restore" });
    await app.click("Copy link");
    assert.equal(app.copied.length, 1);
    await app.emit();
    app.wallet.holds = (request) => request === "issued-after-restore";
    await app.click("Copy link");
    assert.match(app.copied.at(-1), /issued-after-restore/);
  } finally { await app.close(); }
});

test("real App: a Copy that waited for the wallet's lock is dropped once its view has closed", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    // The lock is busy: the press waits for it.
    let release;
    app.wallet.handOutRequest = (request, start) => new Promise((resolve) => { release = () => { start(); resolve(); }; });
    await app.click("Copy link");
    await app.click("Activity");
    await app.settle(() => release());
    assert.deepEqual(app.copied, []);
  } finally { await app.close(); }
});

test("real App: a Copy that waited for the wallet's lock is dropped once the code gives way to the keypad", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    let release;
    app.wallet.handOutRequest = (request, start) => new Promise((resolve) => { release = () => { start(); resolve(); }; });
    await app.click("Copy link");
    await app.click("Add amount");
    await app.settle(() => release());
    assert.deepEqual(app.copied, []);
  } finally { await app.close(); }
});

test("real App: a request on screen is replaced once another tab removes or replaces the wallet", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);

    // Another tab removes the wallet: this tab's next refresh fails, and
    // the request of the wallet removed is no longer offered.
    app.wallet.storedOwner = async () => null;
    app.wallet.issuedAhead = () => null;
    app.wallet.getBalance = async () => { throw new Error("No wallet is stored"); };
    await app.emit({ type: "wallet_changed" });
    assert.equal(await offered(), null);

    // Another wallet is stored by then: its own request shows.
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.emit({ type: "wallet_changed" });
    assert.match(await offered(), /issued-by-wallet-b/);

    // The wallet cannot be told now: no request is left on show.
    app.wallet.checkStored = async () => { throw new Error("Could not read the saved wallet. Try again."); };
    await app.emit({ type: "wallet_changed" });
    assert.equal(await offered(), null);
  } finally { await app.close(); }
});

test("real App: clearing the amount and message shows the held request only for the wallet stored now", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);
    await app.click("Add amount"); await app.amountKey("5"); await app.click("Done");
    assert.match(await offered(), /request-wallet-a/);

    // Another tab has replaced the wallet, and nothing has told this one.
    // Clearing the amount asks for the any-amount request again: it is the
    // replaced wallet's, and is not shown.
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.click("Edit amount"); await app.amountKey("Delete"); await app.click("Done");
    const shown = await offered();
    assert.doesNotMatch(shown, /any-wallet-a|request-wallet-a/);
    assert.match(shown, /issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: an address on show is taken off as another tab changes the wallet, before queued reads settle", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);
    // The wallet's queue is held up: the refresh the event starts never
    // settles. The check made at the event does not wait on it.
    app.wallet.getBalance = () => new Promise(() => {});
    app.wallet.storedOwner = async () => "wallet-b";
    app.wallet.issuedAhead = () => "issued-by-wallet-b";
    await app.emit({ type: "wallet_changed" }, 0);
    assert.match(await offered(), /issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: a request held from before is not shown again once the stored keyfile does not hold it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => { await app.click("Copy link"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.match(await offered(), /any-wallet-a/);
    // Another tab restored an older file of the same wallet, without the
    // address of the request held.
    app.wallet.holds = (request) => request !== "any-wallet-a";
    app.wallet.issuedAhead = () => "issued-again";
    await app.click("Activity"); await app.click("Request");
    assert.match(await offered(), /issued-again/);
  } finally { await app.close(); }
});

test("real App: a change of wallet during Request's first check starts that check again", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const offered = async () => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  try {
    await app.activate("wallet-a");
    // The first check reads wallet a, and is slow to answer.
    let answer;
    app.wallet.checkStored = () => new Promise((resolve) => { answer = resolve; });
    await app.click("Request");
    // Another tab replaces the wallet before that check answers.
    const first = answer;
    app.wallet.checkStored = async () => ({ owner: "wallet-b", holds: () => true, take: () => "issued-by-wallet-b" });
    await app.emit({ type: "wallet_changed" }, 0);
    await app.settle(() => first({ owner: "wallet-a", holds: () => true, take: () => "any-wallet-a" }));
    const shown = await offered();
    assert.doesNotMatch(shown ?? "", /any-wallet-a/);
    assert.match(shown, /issued-by-wallet-b/);
  } finally { await app.close(); }
});

test("real App: a saved request on show is taken off once the stored keyfile does not hold it", async () => {
  const selected = request("selected", "SAVED BY WALLET A");
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([selected]));
    metadata.setItem("glass_shown_request", JSON.stringify(selected.request));
  } });
  const offered = async () => { await app.click("Copy link"); return app.copied.at(-1); };
  try {
    await app.activate("wallet-a");
    await app.expand("SAVED BY WALLET A"); await app.click("Show this request");
    assert.match(await offered(), /selected/);
    // Another tab restores an older file of wallet a, without that address;
    // this tab learns of it only from its next refresh.
    app.wallet.holds = (value) => value !== "selected";
    await app.emit({ type: "balance_update" });
    const shown = await offered();
    assert.doesNotMatch(shown, /selected/);
    assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /SAVED BY WALLET A/);
  } finally { await app.close(); }
});

test("real App: a request made on the pad leaves no other wallet's request on screen behind it", async () => {
  const offered = async (app) => {
    if (app.button("Copy link").disabled) return null;
    await app.click("Copy link");
    return app.copied.at(-1);
  };
  // Request shows wallet a's any-amount request. An amount is asked for,
  // and by the time that request is made the check of the stored wallet
  // finds b, or cannot tell.
  for (const found of ["wallet-b", null]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    try {
      await app.activate("wallet-a");
      await app.click("Request");
      assert.match(await offered(app), /any-wallet-a/);
      app.wallet.checkStored = found
        ? async () => ({ owner: found, holds: () => true, take: () => `issued-by-${found}` })
        : async () => { throw new Error("Could not read the saved wallet. Try again."); };
      await app.click("Add amount"); await app.amountKey("5"); await app.click("Done");
      // The request a made is not shown, and neither is a's any-amount
      // request in its place: b's own, or none.
      const shown = await offered(app);
      if (found) {
        assert.doesNotMatch(shown, /any-wallet-a|request-wallet-a/);
        assert.match(shown, /issued-by-wallet-b/);
      } else assert.equal(shown, null);
      assert.doesNotMatch(app.card()?.getAttribute("aria-label") ?? "", /₿ 5/);
    } finally { await app.close(); }
  }
});

test("real App: a request that cannot be taken from its cache is made under the lock, not a blank screen", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    app.wallet.checkStored = async () => ({ owner: "wallet-a", holds: () => true, take: () => { throw new DOMException("Session storage write denied", "QuotaExceededError"); } });
    await app.click("Request");
    assert.equal(app.button("Copy link").disabled, false);
    await app.click("Copy link");
    assert.match(app.copied.at(-1), /invoice-wallet-a/);
  } finally { await app.close(); }
});

for (const blockedReads of [false, true]) {
  test(`real App: replacement wallet stays isolated and cleanup recovers after ${blockedReads ? "read and removal" : "removal"} failure`, async () => {
    const old = request("old-owned-request", "OLD WALLET REQUEST", 9);
    const app = await harness({ initiallyActive: "old-wallet", blockRemovals: true, seed({ stored, metadata }) {
      metadata.activate("old-wallet");
      metadata.setItem("glass_requests", JSON.stringify([old]));
      metadata.setItem("glass_payees", JSON.stringify({ request: "old-card" }));
      stored.set("glass_requests", JSON.stringify([request("legacy-old-request", "LEGACY OLD REQUEST")]));
      stored.set("glass_payees", JSON.stringify({ request: "legacy-old-card" }));
    } });
    let cleanupCalls = 0;
    const cleanupMetadata = app.wallet.cleanupMetadata;
    app.wallet.cleanupMetadata = async () => { cleanupCalls++; return cleanupMetadata(); };
    try {
      assert.match(app.host.textContent, /OLD WALLET REQUEST/);
      if (blockedReads) app.block();
      await app.activate("new-wallet");
      assert.doesNotMatch(app.host.textContent, /OLD WALLET REQUEST|LEGACY OLD REQUEST/);
      assert.match(app.host.textContent, /Could not clear previous wallet data/);
      app.recover();
      await app.emit(); // The next SDK call retries activation under its lock.
      assert.equal(app.metadata.getItem("glass_payees"), null);
      await app.click("Request");
      await app.click("Add amount"); await app.amountKey("5");
      await app.click("Done");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")).map(row => row.request), ["request-new-wallet-1"]);
      app.metadata.setItem("glass_payees", JSON.stringify({ request: "new-card" }));
      await app.click("Activity");
      assert.doesNotMatch(app.host.textContent, /OLD WALLET REQUEST|LEGACY OLD REQUEST/);
      const beforeRetry = cleanupCalls;
      await app.click("Retry clearing");
      assert.equal(cleanupCalls, beforeRetry + 1, "cleanup retries must reenter the SDK's wallet lock");
      assert.doesNotMatch(app.host.textContent, /Could not clear previous wallet data/);
      assert.equal(app.stored.has("glass_requests"), false);
      assert.equal(app.stored.has("glass_payees"), false);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")).map(row => row.request), ["request-new-wallet-1"]);
      assert.equal(JSON.parse(app.metadata.getItem("glass_payees")).request, "new-card");
    } finally { await app.close(); }
  });
}


test("real App: a delayed Show QR cannot recreate a namespace retired by another tab", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let resumeParse;
  let startParse;
  const parsing = new Promise(resolve => { startParse = resolve; });
  let closed = false;
  try {
    await app.activate("wallet-a");
    app.wallet.parseRequest = async request => {
      startParse();
      return new Promise(resolve => { resumeParse = () => resolve({ address: request, courier: "https://courier.test" }); });
    };
    await app.click("Request"); await app.click("Add amount"); await app.amountKey("5"); await app.click("Done");
    await parsing;
    const events = [];
    const sharedStorage = {
      get length() { return app.stored.size; },
      key: index => [...app.stored.keys()][index] ?? null,
      getItem: key => app.stored.get(key) ?? null,
      setItem(key, value) { app.stored.set(key, value); events.push(key); },
      removeItem(key) { app.stored.delete(key); events.push(key); },
    };
    const other = createWalletMetadata({ storage: sharedStorage, scope: ["app-test"] });
    other.activate("wallet-a"); other.activate("wallet-b");
    assert.deepEqual(other.cleanup().failures, []);
    const current = request("current-b-request", "CURRENT WALLET B");
    other.setItem("glass_requests", JSON.stringify([current]));
    other.setItem("glass_payees", JSON.stringify({ request: "current-b-card" }));
    // These delayed storage events see the completed cleanup, including the
    // removal of the old retirement note in the earlier implementation.
    await app.settle(() => {
      for (const key of events) window.dispatchEvent(new window.StorageEvent("storage", { key }));
    });
    await app.settle(() => resumeParse());
    assert.equal(app.issued(), 1);
    assert.ok(![...app.stored.keys()].some(key => key.includes(',"wallet-a","glass_requests"')),
      "a completed old callback must not recreate the deleted namespace");
    // No later SDK refresh is available to clean up after this stale tab.
    await app.close(); closed = true;
    assert.deepEqual(other.cleanup().failures, []);
    assert.deepEqual(JSON.parse(other.getItem("glass_requests")), [current]);
    assert.equal(JSON.parse(other.getItem("glass_payees")).request, "current-b-card");
  } finally { resumeParse?.(); if (!closed) await app.close(); }
});

test("real App: a delayed old-wallet send failure cannot queue data in the replacement wallet", async () => {
  const app = await harness({ initiallyActive: "old-wallet" });
  let rejectPay;
  let started;
  const paying = new Promise(resolve => { started = resolve; });
  app.wallet.pay = async () => {
    started();
    await new Promise((resolve, reject) => { rejectPay = reject; });
  };
  try {
    await app.activate("old-wallet");
    await app.click("Send");
    await app.payTo("payee");
    await app.amountKey("5");
    await app.click("Slide to send");
    await paying;
    await app.activate("new-wallet");
    await app.settle(() => rejectPay(paymentFailure("not in the ledger yet")));
    assert.doesNotMatch(app.host.textContent, /Last payment still landing|Sending .*failed/);
    assert.equal(app.button("Queue"), undefined);
    assert.equal(app.metadata.getItem("glass_queued"), null);
  } finally { rejectPay?.(paymentFailure("test finished")); await app.close(); }
});


test("real App: a failed metadata activation offers Retry loading, which restores the saved requests and then stays quiet", async () => {
  for (const failure of ["reads", "activation"]) {
    const saved = request("saved-b-outgoing", "SAVED OUTGOING B REQUEST");
    let manager;
    let transactions = 0;
    const driver = createWalletDriver({
      // The SDK retries activation under its lock before running a mutation.
      locked: async change => { transactions++; manager?.activate(manager.identity); return change(); },
      getWallet: () => ({}), publicationRetries: {}, network: {}, couriersUsed: () => [], emitWalletEvent() {},
    });
    const app = await harness({ initiallyActive: failure === "activation" ? "wallet-b" : "wallet-a",
      blockRegistryWrites: failure === "activation", transact: driver.serialized, seed({ metadata }) {
      metadata.activate("wallet-b"); metadata.setItem("glass_requests", JSON.stringify([saved]));
    } });
    manager = app.metadata;
    try {
      if (failure === "reads") app.block();
      await app.activate("wallet-b");
      assert.equal(app.metadata.generation, null, "failed activation leaves the binding unavailable");
      assert.doesNotMatch(app.host.textContent, /SAVED OUTGOING B REQUEST/);
      const retry = () => [...app.host.querySelectorAll('[role="alert"]')]
        .find(alert => alert.textContent.includes("Wallet data not loaded"))?.querySelector("button");
      assert.equal(Boolean(retry()), true, `${failure}: the failure offers a way to load again`);
      await app.click(retry());
      assert.equal(Boolean(retry()), true, "a retry while storage is broken retains the recovery action");
      app.recover();
      // The alert's button alone must reactivate the binding and hydrate the
      // unchanged saved list, before any background SDK call or cleanup retry.
      const beforeRetry = transactions;
      await app.click(retry());
      assert.equal(transactions > beforeRetry, true, "the retry reaches SDK activation");
      assert.notEqual(app.metadata.generation, null);
      assert.doesNotMatch(app.host.textContent, /Wallet data not loaded/);
      assert.match(app.host.textContent, /SAVED OUTGOING B REQUEST/);
      assert.equal(app.metadata.getItem("glass_requests"), JSON.stringify([saved]));
      if (app.button("Retry clearing")) await app.click("Retry clearing");
      await app.emit();
      assert.doesNotMatch(app.host.textContent, /Could not clear|Could not save|Wallet data not loaded/);
      await app.emit(); // Settle refresh state after clearing the other failures.
      const commits = app.commits();
      const settledTransactions = transactions;
      await app.emit();
      assert.equal(app.commits(), commits, "an unchanged recovered history must not cause another render");
      assert.equal(transactions, settledTransactions, "healthy no-op refreshes must not join the wallet queue");
    } finally { await app.close(); }
  }
});

test("real App: finishing initial wallet loading preserves a typed Send draft", async () => {
  const app = await harness();
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  try {
    await app.click("Send");
    await app.payTo("payee-before-loading");
    await app.amountKey("5");
    await app.activate("wallet-a");
    assert.ok(app.button("Change the payment to payee-befo…re-loading"), "the payment typed before loading stays listed");
    assert.match(app.host.textContent, /₿ 5/);
    await app.click("Activity"); await app.click("Send");
    assert.ok(app.button("Change the payment to payee-befo…re-loading"), "the initial draft also survives reopening Send");
    await app.click("Slide to send");
    assert.deepEqual(paid, [{ to: "payee-before-loading", amount: 5 }]);
  } finally { await app.close(); }
});

test("real App: returning to Send preserves the current wallet's scheduled payments", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const paid = [];
  app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Add another payee");
    await app.payTo("bob"); await app.amountKey("3");
    await app.click("Activity"); await app.click("Send");
    assert.ok(app.button("Change the payment to alice…alice"));
    assert.ok(app.button("Change the payment to bob…bob"));
    await app.click("Slide to send 2 payments");
    assert.deepEqual(paid, [[{ to: "alice", amount: 2, attachCard: false }, { to: "bob", amount: 3, attachCard: false }]]);
  } finally { await app.close(); }
});

test("real App: entering a pasted list preserves review across tabs and sends once through payMany", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const paid = [];
  app.wallet.pay = async () => assert.fail("expected a batch");
  app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
  app.wallet.parseRequest = async request => ({ address: request, amount: request === "alice" ? 2 : null });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.payTo("scsv:alice\nbob");
    await app.click("Activity");
    await app.click("Send");
    assert.ok([...app.host.querySelectorAll('input[aria-label^="Amount for"]')].some(input => !input.value));
    assert.equal(paid.length, 0);
    await app.amountKey("3");
    await app.click("Slide to send 2 payments");
    // Requests that name no courier: no card can go.
    assert.deepEqual(paid, [[{ to: "alice", amount: 2, attachCard: false }, { to: "bob", amount: 3, attachCard: false }]]);
  } finally { await app.close(); }
});

test("real App: a withdrawal to a used address asks the wallet to reuse it only after Use anyway", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  const calls = [];
  app.wallet.getBalance = async () => ({ available: 20 });
  Object.assign(app.wallet.withdrawals, {
    available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => true,
    owner: async () => "wallet-a", states: async () => [], list: async () => [],
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
    withdraw: async (...args) => { calls.push(args); },
  });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.payTo("bitcoin-destination");
    assert.match(app.host.textContent, /You already withdrew to this address/);
    assert.equal(Boolean(app.button("Slide to withdraw")), false);
    await app.click("Use anyway");
    await app.amountKey("2");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    // Asked of the wallet its status named (the bound call takes its view).
    assert.deepEqual(calls, [["bitcoin-destination", 2, null, true]]);
  } finally { await app.close(); }
});

test("real App: a late refusal of a used address returns Send to the address choices", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  // Unused when Send reads it; another tab withdraws to it before the slide.
  let used = false;
  const calls = [];
  app.wallet.getBalance = async () => ({ available: 20 });
  Object.assign(app.wallet.withdrawals, {
    available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => used,
    owner: async () => "wallet-a", states: async () => [], list: async () => [],
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
    withdraw: async (...args) => {
      calls.push(args);
      // Refused before any coin, as the wallet says (`paymentOutcome`).
      if (!args[3]) throw Object.assign(new Error("this wallet already withdrew to this script"), { scriptReused: true, paymentOutcome: "not-made" });
    },
  });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.payTo("bitcoin-destination"); await app.amountKey("2");
    used = true;
    await app.click("Slide to withdraw");
    assert.equal(Boolean(app.button("Slide to withdraw")), false, "the pad is left: sliding again would be refused again");
    assert.ok(app.button("Use a new address"));
    await app.click("Use anyway");
    await app.amountKey("2");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    assert.deepEqual(calls.map(args => args[3]), [false, true]);
  } finally { await app.close(); }
});

test("real App: a withdrawal refused over an interrupted one is not offered again", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  let calls = 0;
  app.wallet.getBalance = async () => ({ available: 20 });
  Object.assign(app.wallet.withdrawals, {
    available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
    owner: async () => "wallet-a", states: async () => [], list: async () => [],
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
    withdraw: async () => { calls += 1; throw Object.assign(new Error("nothing was paid now"), { paymentInterrupted: true, interruptedIds: [0] }); },
  });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.payTo("bitcoin-destination"); await app.amountKey("2");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    assert.equal(Boolean(app.button("Slide to withdraw")), false, "Send closes: there is nothing to slide for again");
    assert.match(app.host.textContent, /Check Activity before withdrawing again/);
    assert.match(app.host.textContent, /already in Activity\. Nothing new was sent/);
    assert.equal(app.button("Retry"), undefined, "the attempt is not offered again");
    assert.equal(calls, 1);
  } finally { await app.close(); }
});

test("real App: a withdrawal whose outcome is unknown is not offered again", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  let calls = 0;
  app.wallet.getBalance = async () => ({ available: 20 });
  Object.assign(app.wallet.withdrawals, {
    available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
    owner: async () => "wallet-a", states: async () => [], list: async () => [],
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
    withdraw: async () => { calls += 1; throw Object.assign(new Error("payment storage could not be confirmed"), { reviewPayment: true }); },
  });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.payTo("bitcoin-destination"); await app.amountKey("2");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    assert.equal(Boolean(app.button("Slide to withdraw")), false, "Send closes: there is nothing to slide for again");
    assert.match(app.host.textContent, /Check Activity before withdrawing again/);
    assert.equal(app.button("Retry"), undefined, "the attempt is not offered again");
    assert.equal(calls, 1);
  } finally { await app.close(); }
});

for (const kind of ["single payment", "batch", "withdrawal"]) {
  test(`real App: accepting a ${kind} leaves Send before its background operation finishes`, async () => {
    const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
    let release;
    const waiting = new Promise(resolve => { release = resolve; });
    let started = false, finished = false;
    const operation = async () => { started = true; await waiting; finished = true; };
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = app.wallet.payMany = operation;
    if (kind === "withdrawal") Object.assign(app.wallet.withdrawals, {
      available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
      owner: async () => "wallet-a", states: async () => [], list: async () => [],
      status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
      withdraw: operation,
    });
    const label = kind === "withdrawal" ? "Slide to withdraw" : kind === "batch" ? "Slide to send 2 payments" : "Slide to send";
    try {
      await app.activate("wallet-a"); await app.click("Send");
      await app.payTo(kind === "withdrawal" ? "bitcoin-destination" : "alice");
      await app.amountKey("2");
      if (kind === "batch") {
        await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3");
      }
      await app.click(label);
      assert.equal(finished, false);
      assert.equal(started, true);
      assert.equal(app.pendingSendTransitions(), 1, "handoff schedules Activity without awaiting the wallet");
      assert.equal(app.button(label).dataset.confirmedLabel, "Sending", "handoff does not claim the payment is sent");
      await app.finishSendTransition();
      assert.equal(Boolean(app.button(label)), false, "the pad closes while the operation remains pending");
      assert.match(app.host.textContent, /No transactions yet/);
      assert.equal(finished, false);
      await app.settle(() => release());
      assert.equal(finished, true, "App continues owning the operation after the pad unmounts");
    } finally {
      await app.settle(() => release());
      await app.close();
    }
  });
}

for (const kind of ["single payment", "batch", "withdrawal"]) {
  test(`real App: an early ${kind} failure keeps its reason on the pad without confirming Sent`, async () => {
    const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
    const reason = `The ${kind} could not be started`;
    const fail = async () => { throw paymentFailure(reason); };
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = app.wallet.payMany = fail;
    if (kind === "withdrawal") Object.assign(app.wallet.withdrawals, {
      available: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
      owner: async () => "wallet-a", states: async () => [], list: async () => [],
      status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20 }),
      withdraw: fail,
    });
    const label = kind === "withdrawal" ? "Slide to withdraw" : kind === "batch" ? "Slide to send 2 payments" : "Slide to send";
    try {
      await app.activate("wallet-a"); await app.click("Send");
      await app.payTo(kind === "withdrawal" ? "bitcoin-destination" : "alice"); await app.amountKey("2");
      if (kind === "batch") {
        await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3");
      }
      await app.click(label);
      assert.ok([...app.host.querySelectorAll('[role="alert"]')].some(alert => alert.textContent.includes(reason)),
        "the failure reason must appear on the pad without opening Activity");
      assert.ok(app.button(label), "the rejected attempt leaves the pad open for correction");
      assert.equal(app.button(label).dataset.confirmedLabel, undefined, "a rejected attempt resets confirmation");
      assert.equal(Boolean(app.host.querySelector('[data-confirmed-label="Sent"]')), false);
      assert.equal(app.pendingSendTransitions(), 0, "known no-payment failures cancel the transition");
      await app.finishSendTransition();
      assert.ok(app.button(label));
      await app.click("Activity");
      assert.match(app.host.textContent, new RegExp(reason), "Activity also retains the operation's error");
    } finally { await app.close(); }
  });
}

test("real App: a payment failure after the handoff transition remains visible on Activity", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  let reject;
  const paying = new Promise((_, fail) => { reject = fail; });
  app.wallet.pay = () => paying;
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send"); await app.finishSendTransition();
    assert.equal(Boolean(app.button("Slide to send")), false, "the handoff closes the pad before the reply");
    await app.settle(() => reject(paymentFailure("The publisher could not be reached")));
    assert.match(app.host.textContent, /The publisher could not be reached/);
    assert.equal(Boolean(app.button("Slide to send")), false, "late failure reporting must not reopen the departed pad");
  } finally {
    await app.settle(() => reject(paymentFailure("cleanup")));
    await app.close();
  }
});

for (const batch of [false, true]) {
  test(`real App: an unknown ${batch ? "batch" : "single payment"} outcome does not report a known no-payment failure`, async () => {
    const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
    let attempts = 0;
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = app.wallet.payMany = async () => {
      attempts++;
      throw paymentFailure("The publisher's answer was lost", "unknown");
    };
    const label = batch ? "Slide to send 2 payments" : "Slide to send";
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
      if (batch) {
        await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3");
      }
      await app.click(label);
      assert.equal(attempts, 1);
      assert.equal(app.button(label).dataset.confirmedLabel, "Sending", "an unknown outcome must not reset confirmation for another attempt");
      assert.equal(app.pendingSendTransitions(), 1, "the transition continues while Activity reports the uncertain result");
      assert.equal([...app.host.querySelectorAll('[role="alert"]')].some(alert => alert.textContent.includes("The publisher's answer was lost")), false,
        "an uncertain attempt cannot establish an inline no-payment rejection");
      await app.finishSendTransition();
      assert.equal(Boolean(app.button(label)), false);
      assert.match(app.host.textContent, /The publisher's answer was lost/, "Activity still reports the operation's failure");
      assert.equal(attempts, 1, "showing the uncertain result cannot make another payment");
    } finally { await app.close(); }
  });
}

for (const replacement of ["identity", "generation"]) {
  for (const leaveSend of [false, true]) {
    test(`real App: replacing the wallet ${replacement} clears its Send draft ${leaveSend ? "after leaving Send" : "while Send is open"}`, async () => {
      const app = await harness({ initiallyActive: "wallet-a" });
      try {
        await app.activate("wallet-a");
        await app.click("Send"); await app.payTo("old-payee"); await app.amountKey("5");
        if (leaveSend) await app.click("Activity");
        if (replacement === "generation") {
          const other = createWalletMetadata({ scope: ["app-test"], storage: {
            getItem: key => app.stored.get(key) ?? null,
            setItem: (key, value) => app.stored.set(key, value),
            removeItem: key => app.stored.delete(key),
          } });
          other.activate("wallet-a"); other.activate("wallet-b"); other.activate("wallet-a");
        }
        await app.activate(replacement === "identity" ? "wallet-b" : "wallet-a");
        await app.click("Send");
        assert.equal(Boolean(app.button("Change the payment to old-payee…old-payee")), false, "the previous wallet lifetime's payment must not be restored");
        assert.ok(app.button("Contact"));
        assert.ok(app.host.querySelector('output[aria-label="Amount"]'), "the replacement starts on the amount keypad");
      } finally { await app.close(); }
    });
  }
}

test("real App: finishing initial wallet loading preserves a typed Request draft", async () => {
  const app = await harness();
  try {
    await app.click("Request");
    await app.click("Add amount"); await app.amountKey("7");
    await app.activate("wallet-a");
    assert.equal(app.host.querySelector('textarea[aria-label="Message"]'), null);
    assert.equal(app.host.querySelector('input[aria-label="Amount"]').value,"7");
    assert.equal(app.issued(), 0);
  } finally { await app.close(); }
});

test("real App: Show QR waits for the active wallet's view before saving", async () => {
  const app = await harness();
  let finishHistory;
  const historyReady = new Promise(resolve => { finishHistory = resolve; });
  const getHistory = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => {
    await historyReady;
    return getHistory(...args);
  };
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Add amount"); await app.amountKey("9"); await app.click("Done");
    assert.equal(app.issued(), 0, "an active namespace does not mean the wallet view has loaded");
    assert.ok(app.card(), "the QR stays open while the wallet view loads");
    assert.equal(app.button("Copy link").disabled, true);
    await app.settle(finishHistory);
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].amount, 9);
    assert.equal(rows[0].memo, "");
    assert.equal(app.issued(), 1);
    assert.match(app.card().getAttribute("aria-label"), /₿ 9/);
    assert.equal(app.button("Copy link").disabled, false);
  } finally { finishHistory(); await app.close(); }
});


test("real App: a failed Queue read keeps its retry and saves the draft once storage recovers", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pay = async () => { throw paymentFailure("not in the ledger yet"); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payTo("payee"); await app.amountKey("5"); await app.click("Slide to send");
    await app.click("Activity");
    assert.ok(app.button("Queue"), `a failed send must offer Queue before storage fails: ${app.host.textContent}`);
    app.block();
    await app.emit(); await app.emit();
    assert.ok(app.button("Queue"), "background storage failures must not replace send recovery");
    assert.match(app.host.textContent, /Last payment still landing/);
    // Queue needs a fresh baseline before it can consume the draft.
    const queueOffer = app.button("Queue");
    await app.settle(() => { queueOffer.click(); queueOffer.click(); });
    await app.emit();
    const errors = [...app.host.querySelectorAll('[role="alert"]')].filter(alert => alert.textContent.includes("Could not save wallet data"));
    assert.equal(errors.length, 0, "the queue read failure does not pretend a mutation was attempted");
    assert.match(app.host.textContent, /Could not read queued payments/);
    const queueRetry = app.button("Retry queueing");
    app.recover();
    // The registry could not be read while storage failed, so no
    // generation is known (wallet-metadata.js): the next wallet turn reads
    // it again, as every turn activates the metadata.
    app.metadata.activate("wallet-a");
    await app.settle(() => { queueRetry.click(); queueRetry.click(); });
    const queued = JSON.parse(app.metadata.getItem("glass_queued"));
    assert.equal(queued.length, 1);
    assert.equal(queued[0].address, "payee");
    assert.equal(queued[0].amount, 5);
  } finally { await app.close(); }
});


test("real App: cleanup hydration does not restore the replaced wallet's cached balance", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let finishBalance;
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Balance 5/);
    app.wallet.getBalance = () => new Promise(resolve => { finishBalance = resolve; });
    await app.activate("wallet-b");
    assert.doesNotMatch(app.host.textContent, /Balance 5/);
  } finally {
    finishBalance?.({ available: 0 });
    await app.close();
  }
});


test("real App: a queued Send draft retains its queue association across tabs and removes the paid item", async () => {
  const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  let paid = 0;
  app.wallet.pay = async () => { paid++; };
  try {
    await app.activate("wallet-a");
    await app.click("Queued payment"); await app.click("Send again");
    await app.click("Activity"); await app.click("Send");
    await app.click("Slide to send"); await app.click("Activity");
    assert.equal(paid, 1);
    assert.equal(Boolean(app.button("Queued payment")), false, "the paid draft's original queue item must not remain sendable");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
  } finally { await app.close(); }
});

test("real App: Retry and a queued row's Send again keep the disclosure choices", async () => {
  const queued = { id: "q-card", address: "payee", amount: 5, attach: true, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([queued]));
  } });
  app.book.contacts = [alice];
  const paid = [];
  let refuse = true;
  app.wallet.pay = async (to, amount, options) => {
    paid.push({ to, tell: options.tellSender, attach: options.attachCard });
    if (refuse) { refuse = false; throw paymentFailure("The publisher could not be reached"); }
  };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.click("Pay Alice");
    await app.click("Tell Alice it was me"); await app.amountKey("2"); await app.click("Slide to send");
    await app.settle(() => {});
    await app.click("Tell Alice it was me");
    // The pad keeps the refused payment; Retry, from Activity's notice, opens it again.
    await app.click("Activity");
    await app.click("Retry");
    await app.settle(() => {});
    assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "true", "Retry keeps the latest Tell edit");
    await app.click("Slide to send");
    await app.settle(() => {});
    await app.click("Activity");
    await app.click("Queued payment"); await app.click("Send again");
    await app.settle(() => {});
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "Send again keeps Attach on");
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.equal(JSON.stringify(paid), JSON.stringify([
      { to: "alice-card", tell: false, attach: false }, { to: "alice-card", tell: true, attach: false }, { to: "payee", tell: false, attach: true },
    ]));
  } finally { await app.close(); }
});

test("real App: a batch with a queued payment already sent gives the other payments back to review", async () => {
  const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  const asked = [];
  app.wallet.getBalance = async () => ({ available: 20 });
  // The wallet paid the queued row earlier (its tab closed before the queue
  // heard): the whole batch is refused and nothing is paid now.
  app.wallet.payMany = async (batch) => {
    asked.push(Array.from(batch, (p) => ({ ...p })));
    throw Object.assign(new Error("already paid"), { paidIntents: ["q-one"], paymentIdsPaid: [0], paymentOutcome: "not-made" });
  };
  try {
    await app.activate("wallet-a");
    await app.click("Queued payment"); await app.click("Send again");
    // The row's amount is changed in the draft from the 5 it was paid at.
    await app.amountKey("Delete"); await app.amountKey("7");
    await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3");
    await app.click("Slide to send 2 payments");
    assert.deepEqual(asked.map((b) => b.map((p) => [p.intent ?? null, p.amount])), [[["q-one", 7], [null, 3]]]);
    assert.match(app.host.textContent, /the payment to payee/);
    assert.doesNotMatch(app.host.textContent, /₿ ?7 to payee/, "the draft's amount is not reported as paid");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [], "the row paid earlier is done");
    assert.ok(app.button("Change the payment to bob…bob"), "the unpaid payment is back in Send to review");
    assert.equal(Boolean(app.button("Change the payment to payee…payee")), false, "the paid row is not offered again");
  } finally { await app.close(); }
});

test("real App: a payment the wallet says its intent already paid is told as sent, by that intent's id", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 20 });
  const asked = [];
  // The intent this slide confirmed was paid by an attempt whose answer
  // was lost: it is no queued row's, and its id is the slide's own.
  app.wallet.pay = async (to, amount, options) => {
    asked.push(options.reviewed.id);
    throw Object.assign(paymentFailure("already paid"), { paidIntents: [options.reviewed.id], paymentIdsPaid: [0] });
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    await app.settle(() => {});
    await app.click("Activity");
    assert.equal(asked.length, 1);
    assert.doesNotMatch(app.host.textContent, /Some payments already sent/, "the payment is the one sent, not some other");
    assert.match(app.host.textContent, /This payment was sent earlier, and is in Activity/);
    await app.click("Send");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false, "the payment is not offered again");
  } finally { await app.close(); }
});

test("real App: a batch whose one payment was already paid names it, and gives back only the others", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 20 });
  app.wallet.payMany = async (batch, options) => {
    const alice = options.reviewed.find((intent) => intent.to === "alice");
    throw Object.assign(paymentFailure("already paid"), { paidIntents: [alice.id], paymentIdsPaid: [0] });
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3");
    await app.click("Slide to send 2 payments");
    await app.settle(() => {});
    await app.click("Activity");
    assert.match(app.host.textContent, /Some payments already sent/);
    assert.match(app.host.textContent, /Already sent earlier, and in Activity: the payment to alice…alice\./, "the payment already sent is named");
    await app.click("Review payments");
    assert.ok(app.button("Change the payment to bob…bob"), "the unpaid payment is back in Send to review");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false, "the paid one is not offered again");
  } finally { await app.close(); }
});

test("real App: replacing a queued payee in Send preserves the original queue item", async () => {
  const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  try {
    await app.activate("wallet-a");
    await app.click("Queued payment"); await app.click("Send again");
    await app.click("Remove the payment to payee…payee");
    await app.payTo("other-payee"); await app.amountKey("3");
    await app.click("Slide to send"); await app.click("Activity");
    assert.deepEqual(paid, [{ to: "other-payee", amount: 3 }]);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment]);
    assert.ok(app.button("Queued payment"), "paying the replacement must not complete the original queued intent");
  } finally { await app.close(); }
});

for (const batch of [false, true]) {
  test(`real App: queueing an early refused ${batch ? "batch" : "payment"} transfers its draft to the queue`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    const paid = [];
    let refusing = true;
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = async (to, amount) => {
      if (refusing) throw paymentFailure("Last payment is not in the ledger yet");
      paid.push({ to, amount });
    };
    app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
      if (batch) { await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3"); }
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      await app.click("Activity"); await app.click("Queue");
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.equal(saved.length, batch ? 2 : 1);
      await app.click("Send");
      assert.equal(Boolean(app.button("Change the payment to alice…alice")), false,
        "a saved queue intent cannot also remain as an independently sendable draft");
      assert.ok(app.button("Contact"));
      assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
      refusing = false;
      for (const _ of saved) {
        await app.click("Activity"); await app.click("Queued payment"); await app.click("Send again");
        await app.click("Slide to send");
      }
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [], "sending each queued intent retires it");
      assert.deepEqual(paid.sort((a, b) => a.to.localeCompare(b.to)), batch ? [{ to: "alice", amount: 2 }, { to: "bob", amount: 3 }] : [{ to: "alice", amount: 2 }]);
    } finally { await app.close(); }
  });
}

test("real App: Queue takes a refused payment's switches from the same draft entry as its amount", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    assert.ok(app.button("Slide to send"), "the refusal arrived while the pad was open");
    await app.amountKey("3"); await app.click("Attach my contact card");
    await app.click("Activity"); await app.click("Queue");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ amount, attach }) => ({ amount, attach })), [{ amount: 23, attach: true }],
      "the Attach turned on with the new amount is queued with it");
  } finally { await app.close(); }
});

test("real App: Queue takes a refused payment at the amount its draft was changed to", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    assert.ok(app.button("Slide to send"), "the refusal arrived while the pad was open");
    await app.amountKey("3");
    await app.click("Activity"); await app.click("Queue");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 23 }],
      "the queued row carries the amount last chosen for this intent");
    await app.click("Send");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false,
      "an edited draft entry cannot stay behind as a second payment of the same intent");
    assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
  } finally { await app.close(); }
});

test("real App: a refusal for the last payment still landing offers Queue it on the pad and leaves for Activity", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    assert.match(app.host.textContent, /Last payment still landing/);
    assert.ok(app.button("Queue it"), "the pad offers the queue where the refusal is");
    await app.click("Queue it");
    assert.equal(Boolean(app.button("Slide to send")), false, "queueing finishes Send");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }]);
    assert.equal(app.button("Queue"), undefined, "the banner's Queue is spent with it");
    await app.click("Send");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false, "the queued payment does not stay in the draft");
  } finally { await app.close(); }
});

test("real App: a refusal that is not the last payment landing offers no Queue it", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  app.wallet.pay = async () => { throw paymentFailure("The publisher refused the payment"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    assert.ok(app.button("Slide to send"));
    assert.equal(app.button("Queue it"), undefined);
  } finally { await app.close(); }
});

for (const replacement of [{ address: "carol", amount: 3 }, { address: "alice", amount: 2 }]) {
  for (const delayedSave of [false, true]) {
    test(`real App: ${delayedSave ? "retrying a failed" : "saving an older"} queued intent preserves a newer independent Send draft with ${replacement.address === "alice" ? "identical" : "different"} payment terms`, async () => {
      const app = await harness({ initiallyActive: "wallet-a" });
      app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
      try {
        await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
        await app.click("Slide to send"); await app.click("Activity");
        if (delayedSave) {
          app.blockQueueWrites(); await app.click("Queue");
          assert.match(app.host.textContent, /Could not save wallet data/);
          assert.ok(app.button("Queued payment"), "the unsaved intent remains available as its optimistic queued row");
          await app.click("Send");
          assert.equal(Boolean(app.button("Change the payment to alice…alice")), false,
            "even a failed durable save transfers the intent out of its source draft");
          assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
        } else {
          await app.click("Send");
          await app.click("Remove the payment to alice…alice");
        }
        await app.payTo(replacement.address); await app.amountKey(String(replacement.amount)); await app.click("Activity");
        if (delayedSave) { app.recover(); await app.click("Retry saving"); }
        else await app.click("Queue");
        assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }]);
        await app.click("Send");
        assert.ok(app.button(`Change the payment to ${replacement.address}…${replacement.address}`),
          "only the source draft may be consumed, even when a new intent has identical payment terms");
        if (replacement.address !== "alice") assert.equal(Boolean(app.button("Change the payment to alice…alice")), false);
      } finally { await app.close(); }
    });
  }
}

test("real App: retrying a failed queue save cannot revive its optimistic queued payment after it was paid", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let refusing = true, paid = 0;
  app.wallet.pay = async () => {
    if (refusing) throw paymentFailure("Last payment is not in the ledger yet");
    paid++;
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send"); await app.click("Activity");
    app.blockQueueWrites(); await app.click("Queue");
    assert.ok(app.button("Retry saving"));
    assert.ok(app.button("Queued payment"), "the unsaved queued intent remains reachable");
    await app.click("Send");
    assert.equal(Boolean(app.button("Change the payment to alice…alice")), false, "the queue is the intent's only sendable representation");
    await app.click("Activity"); await app.click("Queued payment"); await app.click("Send again");
    refusing = false;
    await app.click("Slide to send"); await app.click("Activity");
    assert.equal(paid, 1);
    app.recover();
    const retries = [...app.host.querySelectorAll("button")].filter(button => button.textContent === "Retry saving");
    assert.ok(retries.length);
    for (const retry of retries) await app.click(retry);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [],
      "a delayed queued-add retry must not recreate an optimistic queue item that was already paid");
    assert.equal(Boolean(app.button("Queued payment")), false);
  } finally { await app.close(); }
});

for (const oldSave of ["failed", "stalled"]) {
  test(`real App: a ${oldSave} older queue save cannot replace newer queued terms in storage or its optimistic overlay`, async () => {
    const payment = { id: "q-one", address: "alice", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    let holdSave = false, finishSave;
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    }, transact(apply) {
      if (!holdSave) return Promise.resolve().then(apply);
      holdSave = false;
      return new Promise(resolve => { finishSave = () => resolve(apply()); });
    } });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send again");
      await app.amountKey("Delete"); await app.amountKey("3");
      await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("2");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      if (oldSave === "failed") app.blockQueueWrites();
      else holdSave = true;
      await app.click("Queue");
      if (oldSave === "failed") { assert.ok(app.button("Retry saving")); app.recover(); }
      else assert.ok(finishSave);
      await app.click(queuedWithAmount(app, 3)); await app.click("Send again");
      await app.amountKey("Delete"); await app.amountKey("4");
      await app.click("Add another payee"); await app.payTo("carol"); await app.amountKey("1");
      await app.click("Slide to send 2 payments"); await app.click("Activity"); await app.click("Queue");
      const newest = JSON.parse(app.metadata.getItem("glass_queued")).find(row => row.id === payment.id);
      assert.equal(newest.amount, 4);
      assert.ok(queuedWithAmount(app, 4), "an older optimistic update cannot cover the newer saved amount");
      assert.equal(Boolean(queuedWithAmount(app, 3)), false);
      assert.equal(typeof newest.edit, "string");
      if (oldSave === "failed") await app.click("Retry saving");
      else await app.settle(() => finishSave());
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.deepEqual(saved.find(row => row.id === payment.id), newest, "an older save must preserve newer terms and their edit token");
      assert.deepEqual(saved.filter(row => row.id !== payment.id).map(({ address, amount }) => ({ address, amount })).sort((a, b) => a.address.localeCompare(b.address)),
        [{ address: "bob", amount: 2 }, { address: "carol", amount: 1 }], "superseding one entry still saves the old operation's independent payee");
      assert.ok(queuedWithAmount(app, 4));
      assert.equal(Boolean(queuedWithAmount(app, 3)), false);
    } finally { await app.settle(() => finishSave?.()); await app.close(); }
  });
}

test("real App: an unreadable Queue baseline preserves a newer draft until a fresh read can save its edits", async () => {
  const payment = { id: "q-one", address: "alice", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  let holdSave = false, finishSave, releaseSecond, attempts = 0, predecessorSaved = false;
  const secondTurn = new Promise(resolve => { releaseSecond = resolve; });
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
  }, transact(apply) {
    if (!holdSave) return Promise.resolve().then(apply);
    holdSave = false;
    return new Promise(resolve => { finishSave = () => resolve(apply()); });
  } });
  app.wallet.getBalance = async () => ({ available: 100 });
  app.wallet.payMany = async (_items, options) => {
    if (++attempts === 2) {
      await secondTurn;
      assert.equal(predecessorSaved, true, "the newer wallet turn follows its predecessor's metadata acknowledgement");
      options.beforePay();
    }
    throw paymentFailure("Last payment is not in the ledger yet");
  };
  try {
    await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send again");
    await app.amountKey("Delete"); await app.amountKey("3");
    await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("1");
    await app.click("Slide to send 2 payments"); await app.click("Activity");
    holdSave = true; await app.click("Queue"); assert.ok(finishSave);
    await app.click(queuedWithAmount(app, 3)); await app.click("Send again");
    await app.amountKey("Delete"); await app.amountKey("4");
    await app.click("Add another payee"); await app.payTo("carol"); await app.amountKey("1");
    await app.click("Slide to send 2 payments");
    await app.settle(() => finishSave());
    predecessorSaved = true;
    await app.settle(() => releaseSecond());
    await app.click("Activity");
    assert.equal(JSON.parse(app.metadata.getItem("glass_queued")).find(row => row.id === payment.id).amount, 3);
    app.block(); await app.click("Queue");
    assert.match(app.host.textContent, /Could not read queued payments/);
    assert.ok(app.button("Retry queueing"));
    assert.equal(Boolean(queuedWithAmount(app, 4)), false, "a failed baseline read does not install an optimistic edit");
    await app.click("Send");
    assert.equal(app.host.querySelector('[aria-label="Amount for alice…alice"]').value, "4", "the newer amount remains in its source draft");
    assert.ok(app.button("Change the payment to carol…carol"), "the other source payment is preserved too");
    await app.click("Activity"); app.recover(); await app.click("Retry queueing");
    const saved = JSON.parse(app.metadata.getItem("glass_queued"));
    assert.deepEqual(saved.map(({ address, amount }) => ({ address, amount })).sort((a, b) => a.address.localeCompare(b.address)),
      [{ address: "alice", amount: 4 }, { address: "bob", amount: 1 }, { address: "carol", amount: 1 }], "retry uses the fresh revision while retaining the predecessor's independent payee");
    await app.click("Send");
    assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
    assert.equal(app.button("Payment to alice…alice"), undefined, "successful queueing consumes the source only once");
  } finally { app.recover(); await app.settle(() => { finishSave?.(); releaseSecond(); }); await app.close(); }
});

for (const saved of ["{", "{}"]) {
  test(`real App: Queue refuses a ${saved === "{" ? "malformed" : "non-array"} baseline without consuming its draft`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
      await app.click("Slide to send"); await app.click("Activity");
      app.metadata.setItem("glass_queued", saved);
      await app.click("Queue");
      assert.match(app.host.textContent, /Could not read queued payments/);
      assert.ok(app.button("Retry queueing"));
      await app.click("Send");
      assert.ok(app.button("Change the payment to alice…alice"));
      await app.click("Activity"); app.metadata.setItem("glass_queued", "[]");
      await app.click("Retry queueing");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }]);
    } finally { await app.close(); }
  });
}

for (const returnToOldAmount of [false, true]) {
  test(`real App: a queued retry respects another tab's newer edit${returnToOldAmount ? " even when its amount returns to the baseline" : ""}`, async () => {
    const payment = { id: "q-one", address: "alice", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send again");
      await app.amountKey("Delete"); await app.amountKey("3");
      await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("1");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      app.blockQueueWrites(); await app.click("Queue"); app.recover();
      const other = createWalletMetadata({ scope: ["app-test"], storage: {
        getItem: key => app.stored.get(key) ?? null,
        setItem: (key, value) => app.stored.set(key, value),
        removeItem: key => app.stored.delete(key),
      } });
      other.activate("wallet-a");
      other.setItem("glass_queued", JSON.stringify([{ ...payment, amount: 4, edit: "other-edit-1" }]));
      const newest = { ...payment, amount: returnToOldAmount ? 2 : 4, edit: returnToOldAmount ? "other-edit-2" : "other-edit-1" };
      if (returnToOldAmount) other.setItem("glass_queued", JSON.stringify([newest]));
      const key = [...app.stored.keys()].find(key => key.includes('"glass_queued"'));
      await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key })));
      assert.ok(queuedWithAmount(app, newest.amount), "retained optimistic edits respect another tab's revision too");
      assert.equal(Boolean(queuedWithAmount(app, 3)), false);
      await app.click("Retry saving");
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.deepEqual(saved.find(row => row.id === payment.id), newest);
      assert.deepEqual(saved.filter(row => row.id !== payment.id).map(({ address, amount }) => ({ address, amount })), [{ address: "bob", amount: 1 }]);
    } finally { await app.close(); }
  });
}

test("real App: editing an unsaved queued creation persists its latest amount under the same ID", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 100 });
  app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send"); await app.click("Activity");
    app.blockQueueWrites(); await app.click("Queue");
    const before = queuedWithAmount(app, 2);
    assert.ok(before);
    app.recover(); await app.click(before); await app.click("Send again");
    await app.amountKey("Delete"); await app.amountKey("3");
    await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("1");
    await app.click("Slide to send 2 payments"); await app.click("Activity"); await app.click("Queue");
    const newest = JSON.parse(app.metadata.getItem("glass_queued")).find(row => row.address === "alice");
    assert.ok(newest, "the superseding edit saves the local creation even before its original retry");
    assert.equal(newest.amount, 3);
    await app.click("Retry saving");
    const saved = JSON.parse(app.metadata.getItem("glass_queued"));
    assert.deepEqual(saved.filter(row => row.address === "alice"), [newest], "the older creation cannot return beside, or replace, its newer edit");
    assert.ok(queuedWithAmount(app, 3));
    assert.equal(Boolean(queuedWithAmount(app, 2)), false);
  } finally { await app.close(); }
});

test("real App: Queue does not recreate a saved creation that another tab has since removed", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 100 });
  app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send"); await app.click("Activity"); await app.click("Queue");
    assert.equal(JSON.parse(app.metadata.getItem("glass_queued")).length, 1, "the creation is saved");
    await app.click(queuedWithAmount(app, 2)); await app.click("Send again");
    await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("1");
    await app.click("Slide to send 2 payments"); await app.click("Activity");
    const other = createWalletMetadata({ scope: ["app-test"], storage: {
      getItem: key => app.stored.get(key) ?? null,
      setItem: (key, value) => app.stored.set(key, value),
      removeItem: key => app.stored.delete(key),
    } });
    other.activate("wallet-a");
    other.setItem("glass_queued", "[]");
    const key = [...app.stored.keys()].find(key => key.includes('"glass_queued"'));
    await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key })));
    await app.click("Queue");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })),
      [{ address: "bob", amount: 1 }], "only the payee with no queue row is queued; the retired row stays retired");
  } finally { await app.close(); }
});

for (const batch of [false, true]) {
  test(`real App: zeroing a refused ${batch ? "batch entry" : "payment"} rejects Queue atomically and preserves the draft`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
      if (batch) { await app.click("Add another payee"); await app.payTo("bob"); await app.amountKey("3"); }
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      await app.amountKey("Delete"); await app.click("Activity"); await app.click("Queue");
      assert.match(app.host.textContent, /Choose an amount before queueing/);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [], "Queue neither revives the previous positive amount nor partially queues valid peers");
      await app.click("Review payments");
      assert.ok(app.button("Change the payment to alice…alice"));
      if (batch) assert.ok(app.button("Change the payment to bob…bob"));
      assert.equal(Number(app.host.querySelector("[data-current-amount]").value), 0, "the edited zero remains available for correction");
      assert.equal(Boolean(app.button("Paste")), false, "rejection did not consume the source draft");
    } finally { await app.close(); }
  });
}

for (const selected of [null, "payee", "first", "second"]) {
  test(`real App: a queued removal completed after reopening Send reconciles on refusal with ${selected ?? "no survivors"}`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    let deferRemoval = false, finishRemoval;
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    }, transact(apply) {
      if (!deferRemoval) return Promise.resolve().then(apply);
      deferRemoval = false;
      return new Promise(resolve => { finishRemoval = () => resolve(apply()); });
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async items => { paid.push(Array.from(items, item => ({ ...item }))); };
    try {
      await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send again");
      if (selected) {
        await app.click("Add another payee"); await app.payTo("first"); await app.amountKey("3");
        await app.click("Add another payee"); await app.payTo("second"); await app.amountKey("4");
        if (selected !== "second") await app.click(`Change the payment to ${selected}…${selected}`);
      }
      await app.click("Activity"); await app.click("Queued payment");
      deferRemoval = true;
      await app.click("Remove");
      assert.ok(finishRemoval, "the requested removal waits for its durable metadata turn");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment]);
      await app.click("Send");
      assert.ok(app.button("Change the payment to payee…payee"), "the draft reopened before retirement became durable");
      await app.settle(() => finishRemoval());
      await app.click(selected ? "Slide to send 3 payments" : "Slide to send");
      assert.deepEqual(paid, [], "the stale queued item is refused before any payment is made");
      assert.equal(Boolean(app.button("Change the payment to payee…payee")), false,
        "the refusal reconciles the open pad without navigating to Activity or Review payments");
      if (!selected) {
        assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
        assert.ok(app.button("Contact"));
      } else {
        const expected = selected === "payee" ? "first" : selected;
        for (const payee of ["first", "second"]) {
          const row = app.button(`Change the payment to ${payee}…${payee}`);
          assert.ok(row, "unrelated scheduled payments remain on the open pad");
          assert.equal(row.getAttribute("aria-current") === "true", payee === expected);
        }
        await app.click("Slide to send 2 payments");
        assert.deepEqual(paid, [[{ to: "first", amount: 3, attachCard: false }, { to: "second", amount: 4, attachCard: false }]]);
      }
    } finally { await app.settle(() => finishRemoval?.()); await app.close(); }
  });
}

test("real App: a pending queued removal refuses its reopened draft before metadata acknowledges it", async () => {
  const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  let deferRemoval = false, finishRemoval, paid = 0;
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
  }, transact(apply) {
    if (!deferRemoval) return Promise.resolve().then(apply);
    deferRemoval = false;
    return new Promise(resolve => { finishRemoval = () => resolve(apply()); });
  } });
  app.wallet.pay = async () => { paid++; };
  try {
    await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send again");
    await app.click("Activity"); await app.click("Queued payment");
    deferRemoval = true;
    await app.click("Remove");
    assert.ok(finishRemoval, "removal is still waiting for its metadata turn");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment]);
    await app.click("Send");
    assert.ok(app.button("Change the payment to payee…payee"), "the draft reopened before the queued removal was acknowledged");
    await app.click("Slide to send");
    assert.equal(paid, 0, "a requested removal cancels the queued intent before persistence acknowledges it");
    assert.equal(Boolean(app.button("Change the payment to payee…payee")), false, "the structured refusal removes the stale intent from the open draft");
    assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
    assert.equal(app.pendingSendTransitions(), 0, "the refused intent cannot be handed off in the meantime");
    await app.click("Activity"); await app.click("Review payments");
    assert.equal(Boolean(app.button("Change the payment to payee…payee")), false, "reviewing the refusal does not give back the row whose removal is still pending");
    assert.ok(app.host.querySelector('output[aria-label="Amount"]'));
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment], "no metadata completion was needed to enforce the cancellation");
  } finally { await app.settle(() => finishRemoval?.()); await app.close(); }
});

test("real App: another tab's unrelated payment cannot retire an unpaid queued batch", async () => {
  const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  let attempts = 0;
  app.wallet.getBalance = async () => ({ available: 20 });
  app.wallet.payMany = async () => {
    attempts++;
    throw paymentFailure("The batch made no payment");
  };
  try {
    await app.activate("wallet-a"); await app.click("Queued payment"); await app.click("Send again");
    await app.click("Add another payee"); await app.payTo("other"); await app.amountKey("3");
    await app.click("Slide to send 2 payments");
    assert.equal(attempts, 1);
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment], "only this attempt's own outcome can complete its queue IDs");
    assert.ok([...app.host.querySelectorAll('[role="alert"]')].some(alert => alert.textContent.includes("The batch made no payment")));
    await app.click("Activity");
    assert.ok(app.button("Queued payment"), "an unrelated transfer does not make this unpaid intent disappear");
  } finally { await app.close(); }
});

for (const lostReply of [false, true]) {
  test(`real App: a restored batch ${lostReply ? "recorded before a lost reply" : "paid successfully"} completes its original queue item`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async batch => {
      paid.push(Array.from(batch, payment => ({ ...payment })));
      if (lostReply) throw paymentFailure("Publisher reply was lost", "made");
    };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send again");
      await app.click("Add another payee");
      await app.payTo("other-payee"); await app.amountKey("3");
      await app.click("Activity"); await app.click("Send");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      assert.deepEqual(paid, [[{ to: "payee", amount: 5, intent: "q-one", attachCard: false }, { to: "other-payee", amount: 3, attachCard: false }]], "the queued row is paid under its queue id");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
      assert.equal(Boolean(app.button("Queued payment")), false, "a completed batch must retire the queued intent it paid");
    } finally { await app.close(); }
  });
}

for (const batch of [false, true]) {
  test(`real App: a queued item removed while its ${batch ? "batch" : "single payment"} draft is closed leaves only surviving payees on return`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
    app.wallet.payMany = async () => { assert.fail("the retired payee must not remain in a batch"); };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send again");
      if (batch) {
        await app.click("Add another payee");
        await app.payTo("other-payee"); await app.amountKey("3");
      }
      await app.click("Activity");
      await app.click("Queued payment"); await app.click("Remove");
      await app.click("Send");
      assert.equal(app.button("Change the payment to payee…payee"), undefined, "the retired payee is removed from the draft");
      if (batch) {
        assert.ok(app.button("Change the payment to other-paye…ther-payee"), "unrelated scheduled payments survive queue removal");
        await app.click("Slide to send");
      } else {
        assert.ok(app.host.querySelector('output[aria-label="Amount"]'), "returned to the amount entry screen");
      }
      assert.deepEqual(paid, batch ? [{ to: "other-payee", amount: 3 }] : []);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
    } finally { await app.close(); }
  });
}

for (const selected of ["payee", "first", "second"]) {
  test(`real App: removing a queued draft entry preserves survivors with ${selected} selected`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    const paid = [];
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send again");
      await app.click("Add another payee"); await app.payTo("first"); await app.amountKey("3");
      await app.click("Add another payee"); await app.payTo("second"); await app.amountKey("4");
      if (selected !== "second") await app.click(`Change the payment to ${selected}…${selected}`);
      await app.click("Activity"); await app.click("Queued payment"); await app.click("Remove");
      await app.click("Send");
      const expected = selected === "payee" ? "first" : selected;
      for (const payee of ["first", "second"]) {
        const row = app.button(`Change the payment to ${payee}…${payee}`);
        assert.ok(row, "every independent payee remains scheduled");
        assert.equal(row.getAttribute("aria-current") === "true", payee === expected,
          "the selected surviving payment remains on the pad, or the next one replaces a removed selection");
      }
      await app.click("Slide to send 2 payments");
      assert.deepEqual(paid, [[{ to: "first", amount: 3, attachCard: false }, { to: "second", amount: 4, attachCard: false }]]);
    } finally { await app.close(); }
  });
}

for (const batch of [false, true]) {
  test(`real App: a queued ${batch ? "batch item" : "payment"} removed while its wallet turn waits reports no send`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a"); metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let release, paid = 0;
    app.wallet.getBalance = async () => ({ available: 20 });
    const turn = async (options) => {
      await new Promise(resolve => { release = resolve; });
      try { options.beforePay(); }
      catch (error) { error.paymentOutcome = "not-made"; throw error; }
      paid++;
    };
    app.wallet.pay = (_to, _amount, options) => turn(options);
    app.wallet.payMany = (_items, options) => turn(options);
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send again");
      if (batch) {
        await app.click("Add another payee"); await app.payTo("other-payee"); await app.amountKey("3");
      }
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      assert.ok(release, "the wallet turn is waiting before its final signing check");
      await app.click("Activity"); await app.click("Queued payment"); await app.click("Remove");
      await app.settle(() => release());
      assert.equal(paid, 0, "retired queue items cannot be signed after another tab had the wallet turn");
      assert.match(app.host.textContent, /Scheduled payment changed/);
      assert.match(app.host.textContent, /Nothing was sent/);
      await app.click("Review payments");
      assert.equal(app.button("Change the payment to payee…payee"), undefined);
      if (batch) assert.ok(app.button("Change the payment to other-paye…ther-payee"), "the rejected send keeps its other payees for review");
      else assert.ok(app.host.querySelector('output[aria-label="Amount"]'), "returned to the amount entry screen");
    } finally { release?.(); await app.close(); }
  });
}

for (const removeOriginal of [false, true]) {
  test(`real App: queueing a failed restored batch ${removeOriginal ? "does not recreate its removed queued payee" : "updates its queued payee without duplication"}`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let attempts = 0;
    app.wallet.getBalance = async () => ({ available: 20 });
    app.wallet.payMany = async () => { attempts++; throw paymentFailure("Last payment not in the ledger yet"); };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment"); await app.click("Send again");
      await app.amountKey("Delete"); await app.amountKey("3");
      await app.click("Add another payee");
      await app.payTo("other-payee"); await app.amountKey("2");
      await app.click("Activity"); await app.click("Send");
      await app.click("Slide to send 2 payments"); await app.click("Activity");
      if (removeOriginal) {
        await app.click("Queued payment"); await app.click("Remove");
      }
      await app.click("Queue");
      const queued = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.equal(attempts, 1);
      assert.equal(queued.length, removeOriginal ? 1 : 2, "only the new payee needs another queue item");
      const originals = queued.filter(row => row.address === "payee");
      if (removeOriginal) assert.deepEqual(originals, []);
      else {
        assert.equal(originals.length, 1);
        const { edit, reviewed, ...terms } = originals[0];
        assert.deepEqual(terms, { ...payment, amount: 3, tell: false, attach: false }, "a kept payee retains its reviewed disclosure, ID, and creation time");
        // And the intent its slide confirmed, under its queue id, for Send again.
        assert.deepEqual([reviewed.id, reviewed.to, reviewed.amount, reviewed.disclosure], ["q-one", "payee", 3, { tell: null, attach: false }]);
        assert.match(edit, /^[A-Za-z0-9_-]{8,}$/, "the updated terms receive an edit token even when the old row had none");
      }
      assert.deepEqual(queued.filter(row => row.address === "other-payee").map(({ address, amount }) => ({ address, amount })), [{ address: "other-payee", amount: 2 }]);
    } finally { await app.close(); }
  });
}

for (const { restoredDraft, lostReply } of [
  { restoredDraft: false, lostReply: false },
  { restoredDraft: false, lostReply: true },
  { restoredDraft: true, lostReply: false },
  { restoredDraft: true, lostReply: true },
]) {
  test(`real App: a ${lostReply ? "recorded payment with a lost reply" : "successful payment"}${restoredDraft ? " from a reopened Send draft" : ""} stays unsendable while its saved queue removal fails`, async () => {
    const payment = { id: "q-one", address: "payee", amount: 5, created: "2026-11-14T00:00:00.000Z" };
    const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_queued", JSON.stringify([payment]));
    } });
    let paid = 0;
    let savedRemovals = 0;
    app.wallet.getBalance = async () => ({ available: 20 - paid * 5 });
      app.wallet.pay = async () => {
      paid++;
      app.blockQueueWrites();
      if (lostReply) throw paymentFailure("Publisher reply was lost", "made");
    };
    const queueKey = [...app.stored.keys()].find(key => key.includes('"glass_queued"'));
    const set = app.stored.set.bind(app.stored);
    app.stored.set = (key, value) => {
      if (key === queueKey && value === "[]") savedRemovals++;
      return set(key, value);
    };
    try {
      await app.activate("wallet-a");
      await app.click("Queued payment");
      await app.click("Send again");
      if (restoredDraft) {
        await app.click("Activity"); await app.click("Send");
      }
      await app.click("Slide to send");
      await app.click("Activity");
      assert.equal(paid, 1);
      assert.match(app.host.textContent, /Balance 15/);
      assert.match(app.host.textContent, /Could not save wallet data/);
      assert.equal(app.button("Queued payment"), undefined, "a completed queue item cannot be paid again");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [payment], "the failure leaves durable cleanup pending");
      await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key: queueKey })));
      assert.equal(app.button("Queued payment"), undefined, "rehydrating the stale saved list must not restore its Send action");
      app.recover();
      const retry = app.button("Retry saving");
      await app.settle(() => { retry.click(); retry.click(); });
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
      assert.equal(savedRemovals, 1, "repeated cleanup retries persist the removal once");
      assert.equal(paid, 1, "cleanup retries must never create another payment");
      assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
    } finally { await app.close(); }
  });
}

test("real App: a queued old-wallet request removal cannot report a failure on the replacement wallet", async () => {
  const old = request("old-request", "OLD REQUEST");
  const app = await harness({ seed({ metadata }) {
    metadata.activate("old-wallet"); metadata.setItem("glass_requests", JSON.stringify([old]));
  } });
  let delay = false;
  let resume;
  const bind = app.metadata.bind;
  app.metadata.bind = (...args) => {
    const view = bind(...args);
    return { ...view, transact(change) {
      if (!delay) return view.transact(change);
      delay = false;
      return new Promise((resolve, reject) => {
        resume = () => view.transact(change).then(resolve, reject);
      });
    } };
  };
  try {
    await app.activate("old-wallet");
    delay = true;
    await app.expand("OLD REQUEST");
    await app.click("Remove this request");
    assert.ok(resume, "durable removal must wait for the transaction lock");
    assert.doesNotMatch(app.host.textContent, /OLD REQUEST/, "the local removal is visible before its save can run");
    await app.activate("new-wallet");
    // The new wallet is read before anything is asked of it.
    await app.emit();
    await app.click("Request"); await app.click("Add amount"); await app.amountKey("5"); await app.click("Done");
    await app.click("Activity");
    const saved = app.metadata.getItem("glass_requests");
    const finishRemoval = resume; resume = null;
    await app.settle(() => finishRemoval());
    assert.doesNotMatch(app.host.textContent, /Could not remove request|OLD REQUEST/);
    assert.equal(app.button("Retry removing"), undefined);
    assert.equal(app.metadata.getItem("glass_requests"), saved);
    assert.equal(JSON.parse(saved)[0].request, "request-new-wallet-1");
  } finally { await resume?.(); await app.close(); }
});

test("real App: a queued faucet removal preserves another tab's newer attempt on the same request", async () => {
  const old = { ...request("shared-faucet-request", ""), faucet: true, attempt: "old-attempt", state: "queued" };
  const newer = { ...old, attempt: "new-attempt", created: "2026-11-15T00:00:00.000Z" };
  const app = await harness({ seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify([old]));
  } });
  let delay = false;
  let resume;
  const bind = app.metadata.bind;
  app.metadata.bind = (...args) => {
    const view = bind(...args);
    return { ...view, transact(change) {
      if (!delay) return view.transact(change);
      delay = false;
      return new Promise((resolve, reject) => {
        resume = () => view.transact(change).then(resolve, reject);
      });
    } };
  };
  try {
    await app.activate("wallet-a");
    delay = true;
    await app.expand("Asked Faucet");
    await app.click("Remove this ask");
    assert.ok(resume, "the old removal waits for its durable transaction");
    assert.equal(app.button("Remove this ask"), undefined);
    // Another tab retries using the same stable faucet request, then its
    // storage event hydrates this tab while the old removal is pending.
    await app.settle(() => {
      app.metadata.setItem("glass_requests", JSON.stringify([newer]));
      for (const key of app.stored.keys()) {
        if (key.startsWith("glass_wallet_metadata:")) window.dispatchEvent(new window.StorageEvent("storage", { key }));
      }
    });
    await app.expand("Asked Faucet");
    assert.ok(app.button("Remove this ask"), "a pending removal of the old attempt cannot hide the newer one");
    const finishRemoval = resume; resume = null;
    await app.settle(() => finishRemoval());
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [newer]);
    assert.ok(app.button("Remove this ask"), "the committed removal leaves the newer ask visible");
    assert.doesNotMatch(app.host.textContent, /Could not remove request/);
    await app.click("Remove this ask");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [], "the newer attempt has its own removal intent");
  } finally { await resume?.(); await app.close(); }
});

test("real App: a payment refused over an interrupted one made nothing and is not offered again", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  let attempts = 0;
  app.wallet.pay = async () => {
    attempts++;
    throw Object.assign(paymentFailure("an earlier payment was interrupted after it was signed", "not-made"), { paymentInterrupted: true, interruptedIds: [0] });
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    await app.finishSendTransition();
    await app.click("Activity");
    assert.match(app.host.textContent, /Check Activity before sending again/);
    assert.equal(Boolean(app.button("Retry")), false, "the attempt is not offered again");
    assert.equal(Boolean(app.button("Queue")), false);
    assert.equal(attempts, 1);
  } finally { await app.close(); }
});

test("real App: a request of this wallet's own shows how the wallet says it stands, lower too after an older backup is restored", async () => {
  const { paid: _paid, ...asked } = { ...request("asked-request", "LUNCH", 7), address: "asked-request" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify([asked]));
  } });
  let status = { received: 5, payments: [{ id: 1, amount: 5 }], pending: 0, status: "partly_paid" };
  app.wallet.requestStatusOf = (r) => (r === asked.request ? status : { received: 0, payments: [], pending: 0, status: "open" });
  try {
    await app.activate("wallet-a");
    await app.emit();
    assert.match(app.host.textContent, /₿ 5 paid/, "part of it, as the wallet says");
    // Another tab restores an older backup of the same words, whose history
    // lacks that payment: the row says what this copy's history says.
    status = { received: 0, payments: [], pending: 0, status: "open" };
    app.replaceCopy();
    await app.emit();
    assert.doesNotMatch(app.host.textContent, /₿ 5 paid/);
    assert.match(app.host.textContent, /You requested/);
    status = { received: 7, payments: [{ id: 1, amount: 7 }], pending: 0, status: "paid" };
    await app.emit();
    assert.match(app.host.textContent, /Request paid/);
    assert.equal(JSON.parse(app.metadata.getItem("glass_requests"))[0].paid, undefined, "the browser keeps no sum of its own");
  } finally { await app.close(); }
});

test("real App: an old refresh cannot show another generation's received requests", async () => {
  const old = { request: "old-generation-request", hash: "961b6dd3ede3cb8ecbaacbd68de040cd78eb2ed5889130cceb4c49268ea4d506", from: 1, fromName: "Old contact", address: "old", amount: 7, memo: "OLD GENERATION", timestamp: 1, paid: false };
  const app = await harness({ initiallyActive: "wallet-a" });
  let finishHistory;
  try {
    await app.activate("wallet-a");
    app.wallet.getHistory = () => new Promise(resolve => { finishHistory = resolve; });
    await app.emit();
    assert.ok(finishHistory, "the old wallet refresh must be waiting for history");
    const other = createWalletMetadata({ scope: ["app-test"], storage: {
      getItem: key => app.stored.get(key) ?? null,
      setItem: (key, value) => app.stored.set(key, value),
      removeItem: key => app.stored.delete(key),
    } });
    other.activate("wallet-a"); other.activate("wallet-b"); other.activate("wallet-a");
    await app.activate("wallet-a");
    const finish = finishHistory; finishHistory = null;
    await app.settle(() => finish({ transfers: [], requested: [old], contacts: [], introductions: [], publicationFailure: null }));
    assert.doesNotMatch(app.host.textContent, /OLD GENERATION/);
  } finally {
    finishHistory?.({ transfers: [], requested: [], contacts: [], introductions: [], publicationFailure: null });
    await app.close();
  }
});
for (const fail of [false, true]) {
  test(`real App: row removals respond during a stalled courier and ${fail ? "roll back failed saves before retry" : "persist once the lock is free"}`, async () => {
    let release;
    let entered;
    const gate = new Promise(resolve => { release = resolve; });
    const receiving = new Promise(resolve => { entered = resolve; });
    const w = {
      ratchet_pending: () => false, history: () => [], refresh_publications: async () => {},
      incoming: () => [], requests: () => [], sent_requests: () => [], received_requests: () => [], contacts: () => [], introductions: () => [], set_collect_couriers() {}, contacts_courier: () => undefined,
      receive: async () => { entered(); await gate; },
    };
    const driver = createWalletDriver({
      locked: async change => change(), getWallet: () => w,
      publicationRetries: { record() {} }, network: { courier: "slow-courier" },
      couriersUsed: () => ["slow-courier"], emitWalletEvent() {},
    });
    const outgoing = request("outgoing-slow-courier", "OUTGOING ROW");
    const queued = { id: "queued-one", address: "payee", amount: 5, created: outgoing.created };
    const app = await harness({ initiallyActive: "wallet-a", transact: driver.serialized, seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_requests", JSON.stringify([outgoing]));
      metadata.setItem("glass_queued", JSON.stringify([queued]));
    } });
    let cycle;
    try {
      await app.activate("wallet-a");
      cycle = driver.cycle();
      await receiving;
      await app.click("Queued payment"); await app.click("Remove");
      await app.expand("You requested");
      await app.click("Remove this request");
      const hidden = () => {
        assert.equal(app.button("Queued payment"), undefined);
        assert.equal(app.button("Remove this request"), undefined);
        assert.doesNotMatch(app.host.textContent, /OUTGOING ROW/);
      };
      hidden();
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [outgoing]);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), [queued]);
      // Other-tab hydration must retain local pending removals, without
      // replacing the durable lists used when the queued writes finally run.
      await app.settle(() => {
        for (const key of app.stored.keys()) {
          if (key.startsWith("glass_wallet_metadata:")) window.dispatchEvent(new window.StorageEvent("storage", { key }));
        }
      });
      hidden();
      if (!fail) {
        // A new queued row can also be removed before its add reaches the
        // lock. Both intents must persist in order, ending with no row.
        app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
        await app.click("Send"); await app.payTo("new-payee"); await app.amountKey("5");
        await app.click("Slide to send"); await app.click("Activity"); await app.click("Queue");
        assert.ok(app.button("Queued payment"), "queued additions give immediate feedback too");
        await app.click("Queued payment"); await app.click("Remove");
        hidden();
      }
      if (fail) app.block();
      await act(async () => { release(); await cycle; await driver.serialized(() => {}); await tick(); });
      if (fail) {
        assert.ok(app.button("Queued payment"), "failed queue deletion returns its unpaid row");
        await app.expand("You requested");
        assert.ok(app.button("Remove this request"), "failed request deletion returns its row");
        assert.match(app.host.textContent, /Could not save wallet data/);
        assert.match(app.host.textContent, /Could not remove request/);
        app.recover();
        const retries = [...app.host.querySelectorAll("button")].filter(button => /^(Retry saving|Retry removing)$/.test(button.textContent));
        assert.equal(retries.length, 2);
        await act(async () => { for (const retry of retries) retry.click(); await driver.serialized(() => {}); await tick(); });
      }
      hidden();
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), []);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")), []);
      assert.doesNotMatch(app.host.textContent, /Could not save wallet data|Could not remove request/);
    } finally { release(); await cycle; await app.close(); }
  });
}

test("real App: retrying a failed queued addition does not revive a row removed while its save waited", async () => {
  for (const failure of ["queue writes", "reads"]) {
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    const driver = createWalletDriver({
      locked: async change => change(), getWallet: () => ({}),
      publicationRetries: {}, network: {}, couriersUsed: () => [], emitWalletEvent() {},
    });
    const app = await harness({ initiallyActive: "wallet-a", transact: driver.serialized });
    try {
      await app.activate("wallet-a");
      app.wallet.pay = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
      await app.click("Send"); await app.payTo("payee"); await app.amountKey("5");
      await app.click("Slide to send"); await app.click("Activity");
      const held = driver.serialized(() => gate);
      await app.click("Queue");
      await app.click("Queued payment"); await app.click("Remove");
      assert.equal(app.button("Queued payment"), undefined);
      if (failure === "reads") app.block();
      else app.blockQueueWrites();
      await act(async () => { release(); await held; await driver.serialized(() => {}); await tick(); });
      assert.ok(app.button("Retry saving"), "the failed add still offers recovery");
      app.recover();
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), []);
      const retries = [...app.host.querySelectorAll("button")].filter(button => button.textContent === "Retry saving");
      assert.equal(retries.length, failure === "reads" ? 2 : 1);
      if (failure === "reads") {
        // Both writes failed. Cancel the payment by retrying Remove before
        // the earlier Add, so its success must survive that stale add retry.
        await app.click(retries[1]);
        assert.equal([...app.host.querySelectorAll("button")].filter(button => button.textContent === "Retry saving").length, 1);
      }
      assert.equal(app.button("Queued payment"), undefined, "successful removal cancels the failed pending addition");
      await app.click("Retry saving");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [], "retry must respect the later removal");
      assert.equal(app.button("Queued payment"), undefined);
      assert.doesNotMatch(app.host.textContent, /Could not save wallet data/);
    } finally { release(); await app.close(); }
  }
});


test("real App faucet: cached Activity cannot settle recovery until the reopened SDK holds its proof", async () => {
  const coin = "a".repeat(64), address = "faucet-wallet-a";
  const payment = { id: "welcome", coin, direction: "INCOMING", status: "COMPLETED",
    counterparty: address, amount: 5, created: "2026-01-03T00:00:00.000Z" };
  let tail = Promise.resolve(), sdkTransfers = [];
  const serialized = change => { const next = tail.then(change, change); tail = next.catch(() => {}); return next; };
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const app = await harness({ faucet: {}, transact: serialized, seed({ stored, metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([{ faucet: true, provider: null, request: address, address,
      attempt: "restored-recovery", state: "recovering", recovery: true, payment_coins: [coin], before: [],
      created: "2026-01-02T00:00:00.000Z" }]));
    stored.set("glass_app_cache", JSON.stringify({ balance: 5, transfers: [payment] }));
  } });
  const originalBalance = app.wallet.getBalance;
  // The shared wallet queue can delay the first authoritative snapshot while
  // Activity already displays the last browser session's cached payment.
  app.wallet.getBalance = () => serialized(async () => { await gate; return originalBalance(); });
  app.wallet.getHistory = () => serialized(() => ({ transfers: sdkTransfers, requested: [], contacts: [], introductions: [], publicationFailure: null }));
  try {
    await app.activate("wallet-a");
    await act(async () => { release(); await tick(); await tick(); await tick(); });
    assert.equal(app.faucetState().ask?.attempt, "restored-recovery", "the older keyfile has no credited proof");
    assert.equal(app.faucetState().welcomed, null);
    assert.equal(app.metadata.getItem("glass_faucet_welcome"), null);

    sdkTransfers = [payment];
    await app.emit({ type: "transfer_claimed" });
    assert.equal(app.faucetState().ask, null, "the current SDK's receipt settles the same recovery");
    assert.equal(app.faucetState().welcomed, payment.created);
    assert.deepEqual(app.faucetSubmissions, [], "receipt needs no replacement ask");
  } finally { release(); await app.close(); }
});

test("real App faucet: the first welcome waits for the newly created wallet context", async () => {
  let transactions = 0;
  const app = await harness({ newWallet: true, faucet: {}, transact: change => {
    transactions++;
    return Promise.resolve().then(change);
  } });
  try {
    await app.click("Create new wallet");
    assert.equal(app.metadata.identity, null);
    assert.deepEqual(app.faucetSubmissions, []);
    await app.activate("new-wallet");
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].faucet, true);
    assert.equal(rows[0].state, "queued");
    assert.equal(rows[0].scope, app.metadata.bind().token);
    assert.deepEqual(app.faucetSubmissions, ["faucet-new-wallet"]);
    assert.ok(transactions > 0, "the first welcome saves through bound wallet transactions");
  } finally { await app.close(); }
});


test("real App faucet: Get coins opens the faucet and shows its notice above the Activity card", async () => {
  const app = await harness({ faucet: { submit: async () => "new" }, seed({ metadata }) { metadata.activate("wallet-a"); } });
  try {
    await app.activate("wallet-a");
    await app.click("Get coins");
    assert.equal(app.faucetPages.length, 1);
    const balance = app.host.querySelector("[data-activity-balance]");
    const card = app.button("Get coins").closest("[data-card]");
    assert.ok(balance.compareDocumentPosition(card) & window.Node.DOCUMENT_POSITION_FOLLOWING);
    assert.ok(!card.contains(balance));
    assert.match(app.host.textContent, /Faucet opened in a new tab/);
    assert.doesNotMatch(card.textContent, /Faucet opened in a new tab/);
    assert.deepEqual(app.faucetSubmissions, [], "opening the page does not submit a payment");
  } finally { await app.close(); }
});

test("real App faucet: Send's Faucet row pays the faucet's own request, which reads Faucet", async () => {
  const app = await harness({ faucet: { status: { request: "faucet-pays" } }, seed({ metadata }) { metadata.activate("wallet-a"); } });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Pay Faucet");
    assert.ok(app.button("Slide to send"), "the pad opens for the faucet's request");
    assert.equal(JSON.parse(app.metadata.getItem("glass_payees"))["mailbox:mailbox-of-faucet-pays"], "faucet");
  } finally { await app.close(); }
});

test("real App faucet: a persisted queued welcome can retry from Activity without removal", async () => {
  const original = { ...request("faucet-wallet-a", "", 5), faucet: true, provider: null,
    // Asked just now, so the wallet is not yet due to ask again by itself.
    state: "queued", attempt: "before-faucet-restart", before: [], created: new Date().toISOString() };
  const app = await harness({ faucet: { submit: async () => "new" }, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([original]));
  } });
  try {
    await app.activate("wallet-a");
    await app.expand("Asked Faucet");
    assert.match(app.host.textContent, /Queued/);
    assert.doesNotMatch(app.host.textContent, /Not queued|interrupted/);
    assert.ok(app.button("Retry"), "an admitted ask keeps a retry once submission is idle");
    assert.ok(app.button("Remove this ask"));
    assert.equal(app.faucetState().ask.attempt, original.attempt);
    await app.click("Retry");
    assert.equal(app.faucetPages.length, 1, "Retry opens the separate faucet page");
    assert.match(app.host.textContent, /Faucet opened in a new tab/, "Retry says the page is open, as Get coins does");
    assert.deepEqual(app.faucetSubmissions, [], "opening the page does not submit a payment");
    await act(async () => { await app.faucetPage().onAsk(); await tick(); });
    assert.deepEqual(app.faucetSubmissions, [original.request]);
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 1);
    assert.equal(rows[0].request, original.request);
    assert.equal(rows[0].state, "queued");
    assert.notEqual(rows[0].attempt, original.attempt);
    await app.expand("Asked Faucet");
    assert.ok(app.button("Retry"));
    assert.ok(app.button("Remove this ask"));
  } finally { await app.close(); }
});

test("real App faucet: Retry says nothing when the faucet tab did not open", async () => {
  const original = { ...request("faucet-wallet-a", "", 5), faucet: true, provider: null,
    state: "queued", attempt: "before-faucet-restart", before: [], created: new Date().toISOString() };
  const app = await harness({ faucet: { blocked: true, submit: async () => "new" }, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([original]));
  } });
  try {
    await app.activate("wallet-a");
    await app.expand("Asked Faucet");
    await app.click("Retry");
    assert.equal(app.faucetPages.length, 1);
    assert.doesNotMatch(app.host.textContent, /Faucet opened in a new tab/);
  } finally { await app.close(); }
});

test("real App faucet: a queued sign-in opens the separate faucet page for a later claim without removal", async () => {
  const original = { ...request("faucet-wallet-a", "", 100), faucet: true, provider: "github",
    state: "queued", attempt: "earlier-claim", before: [] };
  const app = await harness({ faucet: {}, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([original]));
  } });
  try {
    await app.activate("wallet-a");
    await app.expand("Asked Faucet");
    // Asked long ago with no payment: the row says so rather than Queued.
    assert.match(app.host.textContent, /No payment yet/);
    assert.match(app.host.textContent, /The payment hasn't arrived yet/);
    assert.ok(app.button("Retry"));
    await app.click("Retry");
    assert.equal(app.faucetPages.length, 1);
    assert.ok(app.button("Remove this ask"), "opening Faucet leaves the wallet on Activity");
    assert.deepEqual(app.faucetSubmissions, [], "a claim still requires choosing its sign-in provider");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_requests")), [original]);
  } finally { await app.close(); }
});

test("real App faucet: a delayed welcome keeps its label and ownership after a cancelled sign-in", async () => {
  // A sign-in reads the faucet's campaign and keys before it leaves.
  const priorFetch = globalThis.fetch;
  globalThis.fetch = async () => ({ ok: true, status: 200, json: async () => ({ providers: ["github"], issuer: "https://faucet.test",
    today: 20771, campaign: { start: 20771, days: 2 }, token_keys: [{ day: 0, key: "k0" }, { day: 20772, key: "k2" }] }) });
  const app = await harness({ faucet: {} });
  try {
    await app.activate("wallet-a");
    await act(async () => { await app.faucetState().onAsk(); await tick(); });
    const welcome = app.faucetState().ask;
    await act(async () => { await app.faucetState().onAsk({ provider: "github", navigate: app.faucetNavigate }); await tick(); });
    const claim = app.faucetState().ask;
    assert.notEqual(claim.address, welcome.address, "the sign-in cannot reuse a welcome address with a payout still in flight");
    assert.equal(app.faucetState().address, welcome.address, "the contact book and welcome provenance keep the canonical address");
    assert.equal(JSON.parse(app.metadata.getItem("glass_requests")).length, 2);
    // The sign-in carries the wallet's token requests, never the receiver.
    const login = new URL(app.faucetNavigations[0], "https://wallet.test");
    assert.equal(login.searchParams.get("request"), null);
    assert.ok(login.searchParams.get("tokens"), app.faucetNavigations[0]);
    await act(async () => { window.dispatchEvent(new window.PageTransitionEvent("pageshow", { persisted: true })); await tick(); });
    assert.equal(app.faucetState().ask.state, "failed");
    assert.deepEqual(Array.from(app.faucetState().asks, row => row.attempt), [claim.attempt, welcome.attempt],
      "Request receives the queued welcome as well as the newer failed sign-in");

    app.wallet.getHistory = async () => ({ transfers: [{
      id: "welcome-payment", coin: "a".repeat(64), direction: "INCOMING", counterparty: welcome.address,
      status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], contacts: [], introductions: [], publicationFailure: null });
    await app.emit();
    assert.equal(app.faucetState().ask.attempt, claim.attempt, "the delayed welcome leaves the newer sign-in ask alone");
    assert.equal(app.faucetState().ask.state, "failed");
    assert.ok(app.faucetState().welcomed, "the actual welcome records provenance for its canonical address");
    const labels = JSON.parse(app.metadata.getItem("glass_payees"));
    assert.equal(labels[welcome.address], "faucet");
    assert.equal(labels[claim.address], "faucet", "the separate claim address retains its Activity label");
    await app.click("Send"); await app.click("Contact");
    assert.equal(app.button("Pay Faucet").disabled, true, "the Faucet labels this wallet's own addresses; with no request of its own it cannot be paid");
    assert.doesNotMatch(app.host.textContent, new RegExp(claim.address));
  } finally { globalThis.fetch = priorFetch; await app.close(); }
});



test("real App faucet: a successful retry restores the address, contact label and welcome after startup lookup fails", async () => {
  const app = await harness({ faucet: {} });
  const address = "faucet-wallet-b";
  let failed = true;
  app.wallet.faucetRequest = async () => {
    if (failed) throw new Error("Transient faucet address storage failure");
    return address;
  };
  try {
    await app.activate("wallet-b");
    assert.equal(app.faucetState().address, null);
    assert.equal(JSON.parse(app.metadata.getItem("glass_payees") ?? "{}")[address], undefined);
    failed = false;
    await act(async () => { await app.faucetState().onAsk(); await tick(); });
    assert.equal(app.faucetState().address, address, "the explicit retry heals the active address without reload");
    assert.equal(JSON.parse(app.metadata.getItem("glass_payees"))[address], "faucet");
    assert.equal(app.faucetState().ask.state, "queued");
    app.wallet.getHistory = async () => ({
      transfers: [{ id: "incoming-welcome", coin: "ab".repeat(32), direction: "INCOMING", counterparty: address,
        status: "PRECONFIRMED", amount: 5, created: "2026-11-15T00:00:00.000Z" }],
      requested: [], contacts: [], introductions: [], publicationFailure: null,
    });
    await app.emit();
    assert.equal(app.faucetState().ask, null);
    assert.ok(app.faucetState().welcomed, "Request can now use the saved welcome to offer recovery");
    assert.equal(JSON.parse(app.metadata.getItem("glass_faucet_welcome")).address, address);
  } finally { await app.close(); }
});

test("real App faucet: cancelled retries reuse one unfinished receiver per provider and keep the welcome separate", async () => {
  const app = await harness({ faucet: {} });
  const ask = async provider => act(async () => { await app.faucetState().onAsk(provider ? { provider, navigate: app.faucetNavigate } : undefined); await tick(); });
  const cancel = async () => act(async () => { window.dispatchEvent(new window.PageTransitionEvent("pageshow", { persisted: true })); await tick(); });
  try {
    await app.activate("wallet-a");
    await ask();
    const welcome = app.faucetState().ask;
    await ask("github");
    const github = app.faucetState().ask;
    await cancel();
    await ask("x");
    const x = app.faucetState().ask;
    await cancel();
    assert.notEqual(github.address, welcome.address);
    assert.notEqual(x.address, github.address);
    for (const provider of ["github", "x", "github", "x", "github"]) {
      const original = provider === "github" ? github : x;
      await ask(provider);
      const retried = app.faucetState().ask;
      assert.equal(retried.request, original.request, "restarting the same unfinished claim cannot issue another address");
      assert.equal(retried.created, original.created);
      assert.deepEqual(retried.before, original.before);
      assert.notEqual(retried.attempt, original.attempt, "the OAuth return still has a fresh attempt guard");
      await cancel();
    }
    assert.equal(new Set(app.faucetRequests.filter(value => value.startsWith("claim-"))).size, 2);
    const rows = JSON.parse(app.metadata.getItem("glass_requests"));
    assert.equal(rows.length, 3, "retries replace their logical claim while preserving the other provider and welcome");
    assert.equal(rows.find(row => row.attempt === welcome.attempt).state, "queued");
    assert.deepEqual(Object.keys(JSON.parse(app.metadata.getItem("glass_payees"))).sort(), [welcome.address, github.address, x.address].sort(),
      "cancelled attempts cannot accumulate Faucet labels");

    app.wallet.getHistory = async () => ({ transfers: [{
      id: "github-payment", coin: "b".repeat(64), direction: "INCOMING", counterparty: github.address,
      status: "COMPLETED", amount: 100, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], contacts: [], introductions: [], publicationFailure: null });
    await app.emit({ type: "transfer_claimed" }, 0);
    assert.equal(JSON.parse(app.metadata.getItem("glass_requests")).some(row => row.address === github.address), false);
    assert.ok(JSON.parse(app.metadata.getItem("glass_payees"))[github.address],
      "settling before Activity refreshes must not discard the incoming payment's Faucet label");
    await app.emit();
    assert.equal(app.faucetState().welcomed, null, "a successful claim still cannot settle the separate welcome");
    await ask("github");
    assert.notEqual(app.faucetState().ask.address, github.address, "a paid receiver is retired before a new logical claim");
    const nextClaim = app.faucetState().ask;
    assert.ok(JSON.parse(app.metadata.getItem("glass_payees"))[github.address], "the visible paid claim keeps its label");
    const paidHistory = await app.wallet.getHistory();
    app.wallet.getHistory = async limit => ({ ...paidHistory, transfers: limit === 20 ? [] : paidHistory.transfers });
    await app.emit();
    const labels = JSON.parse(app.metadata.getItem("glass_payees"));
    for (const address of [github.address, welcome.address, x.address, nextClaim.address]) assert.equal(labels[address], "faucet", "a paid claim keeps its label after it leaves Activity");
    await app.activate("wallet-b");
    await app.emit();
    assert.deepEqual(Object.keys(JSON.parse(app.metadata.getItem("glass_payees"))), ["faucet-wallet-b"],
      "a replacement wallet has labels of its own");
  } finally { await app.close(); }
});

test("real App faucet: a paid legacy welcome reconciles through read-only status without another challenged ask", async () => {
  const canonical = "faucet-wallet-a";
  const coin = "c".repeat(64), inspected = [];
  const legacy = { ...request(canonical, "", 100), faucet: true, provider: "github", state: "failed",
    attempt: "legacy-shared-claim", before: [] };
  const app = await harness({ faucet: { inspect: value => { inspected.push(value); return [coin]; } }, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([legacy]));
  } });
  try {
    await app.activate("wallet-a");
    await act(async () => { await app.faucetState().onAsk(); await tick(); });
    assert.deepEqual(app.faucetSubmissions, [canonical]);
    assert.equal(app.faucetState().ask.state, "queued");
    assert.equal(app.faucetState().ask.ambiguous, true);
    app.wallet.getHistory = async () => ({ transfers: [{
      id: "paid-welcome", coin, direction: "INCOMING", counterparty: canonical,
      status: "COMPLETED", amount: 5, created: "2026-11-15T00:00:00.000Z",
    }], requested: [], contacts: [], introductions: [], publicationFailure: null });
    await app.emit({ type: "transfer_claimed" });
    assert.deepEqual(inspected, [canonical]);
    assert.deepEqual(app.faucetSubmissions, [canonical], "receiving a proof does not submit another challenged welcome");
    assert.equal(app.faucetState().ask.attempt, legacy.attempt);
    assert.equal(app.faucetState().ask.state, "failed", "the exact welcome cannot be assigned to the legacy claim");
    assert.ok(app.faucetState().welcomed);
    assert.equal(JSON.parse(app.metadata.getItem("glass_faucet_welcome")).address, canonical);
    assert.equal([...app.host.querySelectorAll("li")].filter(row => row.textContent.includes("Asked Faucet")).length, 1,
      "settling one of two same-request legacy asks leaves exactly the surviving Activity row");
    await app.emit();
    assert.deepEqual(inspected, [canonical], "a settled welcome is not inspected again on later refreshes");
  } finally { await app.close(); }
});

const alice = { id: 1, name: "Alice", card: "alice-card", pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] };
const sentToAlice = { request: "sent-to-alice", hash: "9cf3fac4736e80391968788c34c49a5d8389338ec6618ab7ffff7680086fd14e", amount: 5, memo: "dinner" };
const fromAlice = { id: "asked-hash-1", request: "alice-asks", hash: "ec5acb95af92c8d524b865fc7de6afb2bc29e1f16f6ce2dcadf57d3da6e3718b", from: 1, fromName: "Alice", address: "alice-asks", amount: 5, memo: "lunch", timestamp: 1_800_000_000, paid: false };

async function contactsMode(app) {
  await app.activate("wallet-a");
  await app.click("Activity");
  await app.click("Contacts");
}

test("real App: Faucet alone counts as a contact", async () => {
  const app = await harness({ initiallyActive: "wallet-a", faucet: {} });
  try {
    await contactsMode(app);
    assert.ok(app.button("Faucet"));
    assert.doesNotMatch(app.host.textContent, /No contacts yet|No contact by that name/);
  } finally { await app.close(); }
});

test("real App: a contact's actions are the same on every tab, and Activity's Request opens Request's pad for them", async () => {
  const app = await harness({ initiallyActive: "wallet-a", faucet: { status: { request: "faucet-pays" } } });
  app.book.contacts = [alice];
  try {
    await app.activate("wallet-a");
    await app.click("Activity"); await app.click("Contacts");
    await app.click("Alice");
    for (const action of ["Send to Alice", "Request from Alice", "Edit Alice"]) assert.ok(app.button(action), action);
    await app.click("Request from Alice");
    assert.ok(app.button("Ask Alice"), "Request opens on the pad for Alice");
    await app.amountKey("5"); await app.click("Ask Alice");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "sendRequest").args), '[1,5,""]');
    await app.click("Activity"); await app.click("Contacts");
    await app.click("Faucet");
    assert.equal(app.button("Edit Faucet"), undefined, "the faucet has nothing to edit");
    await app.click("Request from Faucet");
    assert.equal(app.faucetPages.length, 1, "the faucet's Request opens its page");
    assert.deepEqual(app.faucetSubmissions, [], "and asks for nothing by itself");
  } finally { await app.close(); }
});

test("real App: Activity's Contacts and Settings toggles show the contacts card and the settings, and go back", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.click("Activity");
    assert.ok(app.button("Contacts"), "the foot's left toggle");
    assert.ok(app.button("Request settings"), "the foot's right toggle");
    await app.click("Contacts");
    assert.ok(app.button("My contact") && app.button("Add contact"), "the shared contacts card");
    assert.ok(app.button("Show the history"), "the toggle now says how to go back");
    await app.click("Show the history");
    assert.ok(app.button("My contact"), "available beside the balance");
    await app.click("Request settings");
    assert.ok(app.button("Close settings"), "Settings reads Close");
    assert.match(app.host.textContent, /Courier/);
    await app.click("Close settings");
    assert.doesNotMatch(app.host.textContent, /Courier/);
  } finally { await app.close(); }
});

test("real App: My contact shows the wallet's public card, and a new card needs a second tap", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    for (const tab of ["Request", "Send"]) {
      await app.click(tab);
      assert.ok(app.button("My contact"));
    }
    await app.click("My contact");
    assert.ok(app.host.querySelector('[role="dialog"][aria-label="My contact"]'));
    assert.ok(app.button("Gift"), "Send stays mounted behind the dialog");
    assert.ok(app.button("Copy"), "the card's Copy is under its code");
    assert.equal(JSON.stringify(app.contactCalls.map(c => c.name)), '["publicCard"]');
    await app.click("Close my contact");
    assert.equal(app.host.querySelector('[role="dialog"]'), null);
    assert.ok(app.button("Gift"), "returns to Send");
    await app.click("My contact");
    await app.click("New card");
    assert.equal(app.contactCalls.some(c => c.name === "rotatePublicCard"), false, "replacing a card the world holds asks first");
    assert.ok(app.host.textContent.includes("Share the new QR with anyone who wants to add you. Your existing contacts stay connected."));
    await app.click("Tap again to replace");
    assert.equal(app.contactCalls.filter(c => c.name === "rotatePublicCard").length, 1);
    await app.click("Close my contact");
    assert.ok(app.button("Gift"));
  } finally { await app.close(); }
});

test("real App: a contact is added from a card and a name, and sends nothing", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await contactsMode(app);
    await app.click("Add contact");
    await app.fill("Their contact card", "web+scsv:tscsv1bobscard");
    await app.click("Add");
    assert.equal(app.contactCalls.some(c => c.name === "add"), false, "a contact needs a name");
    assert.match(app.host.textContent, /Give the contact a name/);
    await app.fill("Name", "Bob");
    await app.click("Add");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "add").args), '["Bob","tscsv1bobscard"]', "a request link reads as its card");
    assert.match(app.host.textContent, /Bob/);
    assert.match(app.host.textContent, /Added/);
    await app.click("Bob");
    assert.equal(app.button("Request from Bob").disabled, false, "a pending contact can be asked: the request travels in an introduction");
    assert.ok(app.button("Edit Bob"));
  } finally { await app.close(); }
});

test("real App: a contact's name is not taken twice and a bad card is refused", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  app.wallet.parseRequest = async value => {
    if (value === "not-a-card") throw new Error("malformed payment request");
    return { address: value, courier: "https://courier.test", card: true };
  };
  try {
    await contactsMode(app);
    await app.click("Add contact");
    await app.fill("Name", "alice"); await app.fill("Their contact card", "tscsv1other");
    await app.click("Add");
    assert.match(app.host.textContent, /Another contact is called alice/);
    await app.fill("Name", "Carol"); await app.fill("Their contact card", "not-a-card");
    await app.click("Add");
    assert.match(app.host.textContent, /Not a contact card/);
    assert.equal(app.contactCalls.some(c => c.name === "add"), false);
  } finally { await app.close(); }
});

test("real App: Add contact from Request refuses an any-amount payment request as a card", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await contactsMode(app);
    await app.click("Add contact");
    await app.fill("Their contact card", "tscsv1alicesanyamountrequestnomessage00000000");
    await app.fill("Name", "Alice");
    await app.click("Add");
    assert.match(app.host.textContent, /That is a payment request, not a contact card/);
    assert.equal(app.contactCalls.some(c => c.name === "add"), false, "no contact whose requests would never arrive");
  } finally { await app.close(); }
});

test("real App: an introduction is accepted under a name or dismissed", async () => {
  for (const accept of [true, false]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.introductions = [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [] }];
    try {
      await contactsMode(app);
      const row = [...app.host.querySelectorAll("button")].find(b => b.getAttribute("aria-label")?.startsWith("Review the introduction"));
      assert.ok(row, "the introduction is listed");
      await app.click(row);
      if (accept) {
        await app.click("Accept");
        assert.match(app.host.textContent, /Give the contact a name/);
        await app.fill("Name", "Dana"); await app.click("Accept");
        assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "acceptIntroduction").args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e","Dana"]');
        assert.ok(app.button("Dana"), "the accepted contact joins the list");
      } else {
        await app.click("Dismiss");
        assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "dismissIntroduction").args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e",[]]', "a bare introduction is dismissed by its empty set");
        assert.equal([...app.host.querySelectorAll("button")].some(b => b.getAttribute("aria-label")?.startsWith("Review the introduction")), false);
      }
    } finally { await app.close(); }
  }
});

test("real App: a request an introduction carried is Activity's: paid as is, added and paid by a slide, or only added", async () => {
  const introduction = () => [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [{ request: "tscsv1asking", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c", mailbox: "asking-mailbox", amount: 5, memo: "lunch", timestamp: 1_800_000_000 }] }];
  for (const way of ["pay", "add and pay", "add"]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.introductions = introduction();
    const paid = [];
    app.wallet.pay = async (to, amount, options = {}) => { paid.push({ to, amount, tell: !!options.tellSender }); };
    try {
      await contactsMode(app);
      assert.doesNotMatch(app.host.textContent, /Someone/, "not among the contacts");
      await app.click("Show the history");
      assert.match(app.host.textContent, /Someone requests/);
      assert.match(app.host.textContent, /lunch/);
      await app.expand("Someone requests");
      if (way === "pay") {
        await app.click("Slide to pay ₿ 5");
        assert.equal(app.contactCalls.some(c => c.name === "acceptIntroduction"), false, "paid without becoming a contact");
      } else {
        await app.click("Add them as a contact");
        await app.fill("Name", "Dana");
        await app.click(way === "add" ? [...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add contact") : "Slide to add and pay ₿ 5");
        assert.equal(JSON.stringify(app.contactCalls.filter(c => c.name === "acceptIntroduction").map(c => c.args)), '[["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e","Dana"]]', "accepted once");
      }
      await app.settle(() => {});
      // Anonymous, also when added: the wallet tells a new contact nothing
      // until it confirms the acceptance.
      assert.equal(JSON.stringify(paid), way === "add" ? "[]" : '[{"to":"tscsv1asking","amount":5,"tell":false}]');
    } finally { await app.close(); }
  }
});

const introducedBy = (requests) => [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests }];
const asking = (extra = {}) => ({ request: "tscsv1asking", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c", mailbox: "asking-mailbox", amount: 5, memo: "lunch", timestamp: 1_800_000_000, paid: false, settled: false, ...extra });

test("real App: an introduced request being paid from its row offers no second slide, until the payment is refused unmade", async () => {
  for (const outcome of ["unknown", "not-made"]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.introductions = introducedBy([asking()]);
    let attempts = 0, fail;
    app.wallet.pay = () => { attempts++; return new Promise((_, reject) => { fail = reject; }); };
    try {
      await app.activate("wallet-a");
      await app.expand("Someone requests");
      await app.click("Slide to pay ₿ 5");
      assert.equal(attempts, 1);
      assert.equal(app.button("Slide to pay ₿ 5"), undefined, "no slide while the payment is being made");
      assert.equal(app.button("Sending…").disabled, true);
      // The history is mounted again: the payment is the App's, not the row's.
      await app.click("Request"); await app.click("Activity");
      await app.expand("Someone requests");
      assert.equal(app.button("Slide to pay ₿ 5"), undefined, "nor after leaving Activity and coming back");
      assert.equal(app.button("Sending…").disabled, true);
      await app.settle(() => fail(paymentFailure("The publisher could not be reached", outcome)));
      if (outcome === "unknown") {
        assert.equal(app.button("Slide to pay ₿ 5"), undefined, "a payment that may have been made cannot be slid for again");
        assert.ok(app.button("Sending…"));
      } else {
        assert.ok(app.button("Slide to pay ₿ 5"), "a payment not made can be");
        assert.match(app.host.textContent, /Not sent: The publisher could not be reached/, "the row says why");
        await app.click("Slide to pay ₿ 5");
        assert.equal(attempts, 2);
      }
    } finally { await app.close(); }
  }
});

test("real App: Slide to add and pay pays the new contact anonymously, and a refusal leaves their request payable with its reason", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  const paid = [];
  let fail;
  app.wallet.pay = (to, amount, options) => { paid.push({ to, amount, tellSender: options.tellSender }); return new Promise((_, reject) => { fail = reject; }); };
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click("Slide to add and pay ₿ 5");
    await app.settle(() => {});
    assert.equal(JSON.stringify(paid), '[{"to":"tscsv1asking","amount":5,"tellSender":false}]', "anonymous: the wallet tells no contact before it confirms the acceptance");
    assert.doesNotMatch(app.host.textContent, /Someone requests/);
    // As the wallet does: the request is the new contact's once accepted.
    app.book.requested = [{ request: "tscsv1asking", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c", mailbox: "asking-mailbox", from: app.book.contacts.length, fromName: "Dana", amount: 5, memo: "lunch", created: "2026-11-16T00:00:00.000Z", paid: false }];
    await app.emit();
    await app.expand("Dana");
    assert.equal(app.button("Pay this request").disabled, true, "the contact's request is being paid: nothing to pay again");
    assert.equal(app.button("Pay this request").textContent, "Sending…");
    await app.settle(() => fail(paymentFailure("The publisher could not be reached")));
    assert.match(app.host.textContent, /Not sent: The publisher could not be reached/, "the reason is in the row");
    assert.equal(app.button("Pay this request").disabled, false, "and the request can be paid");
    assert.equal(app.button("Pay this request").textContent, "Pay");
  } finally { await app.close(); }
});

test("real App: introduced requests are keyed by who sent them, and a time out of range does not stop Activity", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const far = 1e20;
  app.book.introductions = [
    { card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: far, requests: [asking({ timestamp: far })] },
    { card: "tscsv1other", mailbox: "fa8eb302a0ed78280a270d5b6f8ebc22f278a4898ed6b7e162bb5820722259f0", timestamp: far, requests: [asking({ timestamp: far })] },
  ];
  try {
    await app.activate("wallet-a");
    const rows = [...app.host.querySelectorAll("button[aria-expanded]")].filter(b => b.textContent.includes("Someone requests"));
    assert.equal(rows.length, 2, "the same request from two senders is a row for each");
    await contactsMode(app);
  } finally { await app.close(); }
});

test("real App: Dismiss this request names the requests its row showed, and one arrived since keeps them all", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  const second = asking({ request: "tscsv1second", hash: "cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae", mailbox: "second-mailbox", amount: 3, memo: "dinner" });
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    // The wallet takes a second request from the same sender; the row has not been read again.
    app.book.introductions = introducedBy([asking(), second]);
    await app.click("Dismiss this request");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "dismissIntroduction").args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e",["693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c"]]', "only the request shown is named");
    assert.equal(app.book.introductions.length, 1, "the wallet refused: nothing is deleted");
    assert.match(app.host.textContent, /dinner/, "the row is read again, with the request that arrived");
    assert.match(app.host.textContent, /lunch/, "and the one shown, to decide again");
    await app.expand("dinner");
    await app.click("Dismiss this request");
    assert.equal(JSON.stringify(app.contactCalls.filter(c => c.name === "dismissIntroduction").at(-1).args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e",["693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c","cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae"]]');
    assert.equal(app.book.introductions.length, 0, "with every request shown, it is dismissed");
    assert.doesNotMatch(app.host.textContent, /Someone requests/);
  } finally { await app.close(); }
});

test("real App: a second sender's introduction of the same request raises its own notice", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    app.book.introductions = introducedBy([asking()]);
    await app.emit();
    assert.match(app.host.textContent, /Someone requests ₿ 5/);
    await app.click([...app.host.querySelectorAll("button")].find(b => b.textContent.includes("Someone requests ₿ 5")));
    await app.click("Request");
    assert.doesNotMatch(app.host.textContent, /Someone requests ₿ 5/, "the notice was taken");
    app.book.introductions = [...introducedBy([asking()]), { card: "tscsv1other", mailbox: "fa8eb302a0ed78280a270d5b6f8ebc22f278a4898ed6b7e162bb5820722259f0", timestamp: 1_800_000_000, requests: [asking()] }];
    await app.emit();
    assert.match(app.host.textContent, /Someone requests ₿ 5/, "another sender forwarding the same signed request is news");
  } finally { await app.close(); }
});

test("real App: an introduced request the wallet says was paid raises no notice", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.emit();
    app.book.introductions = introducedBy([asking({ paid: true, settled: true })]);
    await app.emit();
    assert.equal(/Someone requests/.test(app.host.textContent), false, "a paid request is no new request");
  } finally { await app.close(); }
});

test("real App: an introduced request the balance does not cover offers no slide", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking({ amount: 9 })]);
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    assert.equal(app.button("Slide to pay ₿ 9"), undefined);
    assert.match(app.host.textContent, /Not enough balance/);
    await app.click("Add them as a contact");
    assert.equal(app.button("Slide to add and pay ₿ 9"), undefined, "nor the form's");
    assert.match(app.host.textContent, /Not enough balance/);
    assert.ok([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add contact"), "they can still be added");
  } finally { await app.close(); }
});

test("real App: a name form in the history is focused in the tap that opens it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  app.wallet.getHistory = async () => ({ transfers: [{ id: "3", coin: "f", direction: "OUTGOING", counterparty: "stranger-address", recipientMailbox: "stranger-mailbox", status: "COMPLETED", amount: 1, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
    requested: [], contacts: [], introductions: app.book.introductions, publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    await app.click("Add them as a contact");
    assert.equal(document.activeElement, app.host.querySelector('input[aria-label="Name"]'), "the introduction's name field");
    await app.click("Cancel");
    await app.click([...app.host.querySelectorAll("button[aria-expanded]")].find(b => !b.textContent.includes("Someone requests")));
    await app.click("Name");
    assert.equal(document.activeElement, app.host.querySelector('input[aria-label="Name"]'), "a payee's name field");
  } finally { await app.close(); }
});

test("real App: Activity, Send and Request expose the same wallet settings", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    let expected;
    for (const tab of ["Activity", "Send", "Request"]) {
      await app.click(tab);
      await app.click("Settings");
      const card = app.button("Hold for backup").closest("[data-card]");
      const labels = [...card.querySelectorAll("button")].map(button => button.textContent);
      if (!expected) expected = labels;
      assert.deepEqual(labels, expected);
      assert.ok(app.button("Attach my card by default"));
      assert.ok(app.button("Accept contact cards with payments"));
      await app.click("Close settings");
    }
  } finally { await app.close(); }
});

test("real App: Hold for backup shows the words in the history card until Close, or says they cannot be read", async () => {
  for (const readable of [true, false]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.wallet.backupWords = async () => { if (!readable) throw new Error("keyfile unreadable"); return "alpha beta gamma"; };
    try {
      await app.activate("wallet-a");
      assert.equal(app.button("Hold for backup"), undefined);
      await app.click("Settings");
      await app.click("Hold for backup");
      await app.settle(() => {});
      const words = app.host.querySelector('section[aria-label="Your 12 backup words"]');
      assert.ok(words, "in the card");
      assert.equal(document.activeElement, words, "focus starts on the words");
      assert.equal(app.button("Hold for backup"), undefined, "Hold for backup reads Close");
      if (readable) assert.equal([...words.querySelectorAll("li")].map(li => li.textContent).join(" "), "alpha beta gamma");
      else {
        assert.equal(words.querySelector('[role="alert"]').textContent, "Could not read the backup words");
        assert.equal(words.querySelector("li"), null);
      }
      await app.click("Close the backup words");
      assert.equal(app.host.querySelector('section[aria-label="Your 12 backup words"]'), null);
      assert.ok(app.button("Hold for backup"));
    } finally { await app.close(); }
  }
});

test("real App: an introduction is not dismissed while a request it carried is unpaid or its payment has not landed", async () => {
  const other = { request: "tscsv1second", hash: "cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae", address: "second-address" };
  const app = await harness({ initiallyActive: "wallet-a" });
  const show = async requests => { app.book.introductions = introducedBy(requests); await app.emit(); };
  const dismissed = () => app.contactCalls.filter(c => c.name === "dismissSettledIntroduction").length;
  try {
    await app.activate("wallet-a");
    await show([asking({ paid: true, settled: true }), asking({ ...other })]);
    assert.equal(dismissed(), 0, "one request is still open");
    assert.equal(app.host.querySelectorAll("button[aria-expanded]").length, 1, "only the open one is listed");
    await show([asking({ paid: true, settled: true }), asking({ ...other, paid: true })]);
    assert.equal(dismissed(), 0, "its payment has not landed");
    assert.doesNotMatch(app.host.textContent, /Someone requests/, "a request paid is not listed, landed or not");
    await show([asking({ paid: true, settled: true }), asking({ ...other, paid: true, settled: true })]);
    assert.equal(dismissed(), 1, "nothing is left to decide");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "dismissSettledIntroduction").args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e",["693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c","cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae"]]', "the wallet is told exactly the requests seen");
  } finally { await app.close(); }
});

test("real App: a settled introduction the wallet refused to dismiss is asked again with a later listing", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const show = async requests => { app.book.introductions = introducedBy(requests); await app.emit(); };
  const dismissed = () => app.contactCalls.filter(c => c.name === "dismissSettledIntroduction").length;
  const decide = app.wallet.contactBook.dismissSettledIntroduction;
  let refuse = true;
  app.wallet.contactBook.dismissSettledIntroduction = async (...args) => {
    if (!refuse) return decide(...args);
    app.contactCalls.push({ name: "dismissSettledIntroduction", args });
    return false;
  };
  try {
    await app.activate("wallet-a");
    await show([asking({ paid: true, settled: true })]);
    assert.equal(dismissed(), 1);
    refuse = false;
    await show([asking({ paid: true, settled: true })]);
    assert.equal(dismissed(), 2, "a refusal is not cached");
    assert.equal(app.book.introductions.length, 0);
  } finally { await app.close(); }
});

test("real App: an introduced request's notice opens Activity's history, and one paid there leaves", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    const asking = { request: "tscsv1asking", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c", mailbox: "asking-mailbox", amount: 5, memo: "lunch", timestamp: 1_800_000_000 };
    app.wallet.getHistory = async () => ({ transfers: [], requested: [], contacts: [], introductions: [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [asking] }], publicationFailure: null });
    await app.emit();
    assert.match(app.host.textContent, /Someone requests ₿ 5/);
    await app.click([...app.host.querySelectorAll("button")].find(b => b.textContent.includes("Someone requests ₿ 5")));
    assert.match(app.host.textContent, /Someone requests/);
    assert.ok(app.button("Request settings"), "on Activity");
    app.wallet.getHistory = async () => ({ transfers: [{ id: "9", coin: "e", direction: "OUTGOING", counterparty: "asking-address", recipientMailbox: "asking-mailbox", status: "COMPLETED", amount: 5, created: "2026-11-16T00:00:00.000Z" }],
      requested: [], contacts: [], introductions: [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [{ ...asking, paid: true, settled: true }] }], publicationFailure: null });
    await app.emit();
    assert.doesNotMatch(app.host.textContent, /Someone requests/, "the payment's row stands for it");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "dismissSettledIntroduction")?.args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e",["693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c"]]', "nothing is left to decide");
  } finally { await app.close(); }
});

test("real App: a received payment that carries a card offers Add as contact, with the card in the form", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const payment = { id: "7", coin: "c".repeat(64), direction: "INCOMING", status: "COMPLETED", counterparty: "mine", amount: 5, created: "2026-01-03T00:00:00.000Z", payerCard: "tscsv1payer" };
  app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.expand("Received");
    await app.click("Add as contact");
    await app.fill("Name", "Payer");
    await app.click("Add");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "add").args), '["Payer","tscsv1payer"]');
  } finally { await app.close(); }
});

test("real App: with contact cards not accepted, a received payment that carries one offers no Add as contact", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const payment = { id: "7", coin: "c".repeat(64), direction: "INCOMING", status: "COMPLETED", counterparty: "mine", amount: 5, created: "2026-01-03T00:00:00.000Z", payerCard: "tscsv1payer" };
  app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.click("Request settings");
    await app.click("Accept contact cards with payments");
    await app.settle(() => {});
    assert.equal(app.metadata.getItem("glass_accept_cards"), "false", "kept with this wallet's metadata");
    await app.click("Close settings");
    assert.match(app.host.textContent, /Received/);
    assert.equal(app.host.querySelector("button[aria-expanded]"), null, "the card is not surfaced: the row has nothing to open");
    assert.equal(app.button("Add as contact"), undefined);
    await app.click("Request settings");
    await app.click("Accept contact cards with payments");
    await app.click("Close settings");
    await app.expand("Received");
    assert.ok(app.button("Add as contact"), "offered again once accepted");
  } finally { await app.close(); }
});

test("real App: the pad's attach switch reaches the wallet's pay call", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [{ ...alice, pending: true }];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, amount, tell: options.tellSender, attach: options.attachCard }); };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.click("Attach my contact card"); await app.amountKey("2"); await app.click("Slide to send");
    assert.equal(JSON.stringify(paid), '[{"to":"alice-card","amount":2,"tell":false,"attach":true}]');
  } finally { await app.close(); }
});

test("real App: an Attach switch left alone sends what it showed, though the setting changed elsewhere since, and the next pad shows the new setting", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [{ ...alice, pending: true }];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, amount, attach: options.attachCard }); };
  let setting = false;
  app.wallet.contactBook.shareCard = async () => setting;
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2");
    await app.settle(() => {});
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "false");
    // Turned on in another tab while this pad shows it off.
    setting = true;
    await app.click("Slide to send");
    assert.equal(JSON.stringify(paid), '[{"to":"alice-card","amount":2,"attach":false}]', "the payer gets what they saw");
    await app.settle(() => {});
    // The next pad reads it.
    await app.click("Activity"); await app.click("Send");
    await app.click("Pay Alice");
    await app.settle(() => {});
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "the setting as it is now");
  } finally { await app.close(); }
});

test("real App: a payment the wallet refuses as its disclosure changed is decided again on the pad, for another slide", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => {
    paid.push({ to, tell: options.reviewed.disclosure.tell, id: options.reviewed.id });
    if (paid.length > 1) return;
    // Another tab changed the contacts since the slide: Alice can no longer be told.
    app.book.contacts = [{ ...alice, pending: true }];
    throw Object.assign(paymentFailure("Who is told or whether your card goes has changed; nothing was sent"), { disclosureChanged: true });
  };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2");
    await app.settle(() => {});
    assert.equal(!!app.button("Tell Alice it was me"), true, "reviewed: Alice told");
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.equal(JSON.stringify(paid.map(({ to, tell }) => ({ to, tell }))), '[{"to":"alice-card","tell":1}]', "the wallet is told whom the payer reviewed");
    assert.match(app.host.textContent, /nothing was sent/, "the pad says why");
    assert.equal(!!app.button("Tell Alice it was me"), false, "and shows the payment as the wallet now decides it");
    await app.click("Slide to send");
    assert.equal(paid[1].tell, null, "the next slide confirms the terms shown now");
    assert.notEqual(paid[1].id, paid[0].id, "as another intent");
  } finally { await app.close(); }
});

test("real App: Retry pays the reviewed intent again, with the disclosure reviewed, though the setting changed since", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [{ ...alice, pending: true }];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => {
    paid.push({ attach: options.attachCard, id: options.reviewed.id });
    if (paid.length === 1) throw paymentFailure("The publisher refused the payment");
  };
  let setting = true;
  app.wallet.contactBook.shareCard = async () => setting;
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2");
    await app.settle(() => {});
    await app.click("Slide to send");
    await app.settle(() => {});
    // Turned off in another tab; the payment's Retry still shows what was reviewed.
    setting = false;
    await app.click("Activity");
    await app.click("Retry");
    await app.settle(() => {});
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "the reviewed choice, not the setting now");
    await app.click("Slide to send");
    assert.deepEqual(paid.map(({ attach }) => attach), [true, true]);
    assert.equal(paid[1].id, paid[0].id, "the same intent, which the wallet pays once");
  } finally { await app.close(); }
});

test("real App: a row's payment asks the wallet to find its request open, tells nobody and attaches no card", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  const paid = [];
  // Another tab paid this request since this row was listed.
  app.wallet.pay = async (to, amount, options) => {
    paid.push({ to, tell: options.tellSender, attach: options.attachCard, open: options.requireUnpaid === true });
    throw Object.assign(paymentFailure("This request was already paid or dismissed, or is in this payment twice; nothing was sent"), { requestAlreadySettled: true });
  };
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    await app.click("Slide to pay ₿ 5");
    await app.settle(() => {});
    assert.deepEqual(paid, [{ to: "tscsv1asking", tell: false, attach: false, open: true }]);
    assert.match(app.host.textContent, /Not sent/, "the row says nothing was sent");
    assert.match(app.host.textContent, /already paid or dismissed/);
  } finally { await app.close(); }
});

test("real App: a row's payment refused over an interrupted one is released, with the warning kept", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  let attempts = 0;
  // An earlier payment was cut short after it was signed: the wallet
  // refuses this one and says it made nothing.
  app.wallet.pay = async () => {
    attempts++;
    throw Object.assign(paymentFailure("an earlier payment was interrupted after it was signed", "not-made"), { paymentInterrupted: true, interruptedIds: [0] });
  };
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    await app.click("Slide to pay ₿ 5");
    await app.settle(() => {});
    assert.equal(attempts, 1);
    assert.match(app.host.textContent, /Check Activity before sending again/, "the earlier transfer is warned of");
    assert.equal(Boolean(app.button("Sending…")), false, "the row is not held as sending");
    assert.ok(app.button("Slide to pay ₿ 5"), "its request is payable again, as the wallet made nothing");
  } finally { await app.close(); }
});

test("real App: no Attach for a request with no courier, nor for the faucet's request however it is spelt", async () => {
  const app = await harness({ initiallyActive: "wallet-a", faucet: { status: { request: "faucet-pays" } } });
  const parse = app.wallet.parseRequest;
  // Any spelling of the faucet's request names its mailbox; "direct" names no courier.
  app.wallet.parseRequest = async request => {
    const parsed = await parse(String(request).toLowerCase());
    return String(request) === "direct" ? { ...parsed, courier: null } : parsed;
  };
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, attach: options.attachCard }); };
  try {
    await app.activate("wallet-a");
    for (const to of ["direct", "FAUCET-PAYS"]) {
      await app.click("Send"); await app.payTo(to); await app.amountKey("1");
      await app.settle(() => {});
      assert.equal(app.button("Attach my contact card"), undefined, to);
      await app.click("Slide to send");
      await app.settle(() => {});
      await app.click("Activity");
    }
    assert.equal(JSON.stringify(paid.map(p => p.attach)), "[false,false]", "and no card goes");
    await app.click("Send"); await app.payTo("someone"); await app.amountKey("1");
    assert.ok(app.button("Attach my contact card"), "a payee with a courier is offered it");
  } finally { await app.close(); }
});

test("real App: the pad offers no switch and no slide until the wallet decides whom it can tell", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, amount, tell: options.tellSender, attach: options.attachCard }); };
  const decide = app.wallet.contactBook.recipient;
  let answer;
  app.wallet.contactBook.recipient = request => new Promise(resolve => { answer = () => resolve(decide(request)); });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2");
    assert.ok(answer, "the wallet is asked");
    assert.equal(app.button("Attach my contact card"), undefined, "no Attach before the answer");
    assert.equal(app.button("Tell Alice it was me"), undefined);
    await app.click("Slide to send");
    assert.deepEqual(paid, [], "nothing is sent while undecided");
    await app.settle(() => answer());
    assert.ok(app.button("Tell Alice it was me"), "Tell once the wallet names Alice");
    assert.equal(app.button("Attach my contact card"), undefined);
  } finally { await app.close(); }
});

test("real App: a request is sent to a contact and taken back", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  try {
    await app.activate("wallet-a");
    await app.click("Request"); await app.click("Add amount"); await app.amountKey("5");
    await app.click("Done");
    await app.click("Ask a contact");
    await app.click("Alice");
    await app.click("Ask Alice");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "sendRequest").args), '[1,5,""]');
    await app.click("Activity"); await app.click("Contacts");
    assert.match(app.host.textContent, /1 open request/);
    await app.click("Alice"); await app.click("Edit Alice");
    assert.match(app.host.textContent, /Requests sent/);
    await app.click("Cancel the request for ₿ 5");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "cancelRequest").args), '[1,"hash-1-5"]');
    assert.doesNotMatch(app.host.textContent, /Cancel the request/, "a cancelled request cannot be cancelled again");
    assert.match(app.host.textContent, /Cancelled/);
  } finally { await app.close(); }
});

test("real App: a contact is renamed and given a courier of its own", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  try {
    await contactsMode(app);
    await app.click("Alice"); await app.click("Edit Alice");
    await app.fill("Name", "Alicia");
    await app.click("Save");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "rename").args), '[1,"Alicia"]');
    await app.click("Alicia"); await app.click("Edit Alicia");
    await app.click("courier.test");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "setCourier").args), '[1,"https://courier.test"]');
    await app.click("Same as mine");
    assert.equal(app.contactCalls.filter(c => c.name === "setCourier").at(-1).args[1], undefined);
  } finally { await app.close(); }
});

// Each wallet-scoped action takes the view of what it acts on, and is refused
// once another wallet, another copy of the same seed included, is open: the
// call never reaches the wallet (`boundCalls` records it as not held).
const refusedCalls = (app) => app.boundCalls.filter(c => !c.held).map(c => c.name);

test("real App: Ask Alice, picked before another copy of the wallet replaced this one, sends nothing to its contact of that id", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  try {
    await contactsMode(app);
    await app.click("Alice"); await app.click("Request from Alice");
    await app.amountKey("5");
    // Another tab restores an older backup of the same words, where contact
    // 1 is Bob, and Ask Alice is pressed before this tab has read it: the
    // wallet refuses it.
    app.replaceCopy();
    app.book.contacts = [{ ...alice, name: "Bob", card: "bob-card" }];
    await app.click("Ask Alice");
    assert.equal(app.contactCalls.some(c => c.name === "sendRequest"), false, "Bob is not asked");
    assert.deepEqual(refusedCalls(app), ["sendRequest"]);
    // Once read, the screen is the other copy's: the pad that named Alice
    // is gone, and nothing it held can be asked again.
    await app.emit();
    assert.equal(Boolean(app.button("Ask Alice")), false, "the pad is retired with the copy it was read from");
    assert.equal(app.contactCalls.some(c => c.name === "sendRequest"), false);
  } finally { await app.close(); }
});

test("real App: a contact's page open as another copy of the wallet is read returns to the list, and saves nothing", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  try {
    await contactsMode(app);
    await app.click("Alice"); await app.click("Edit Alice");
    await app.fill("Name", "Alicia");
    app.replaceCopy();
    await app.emit();
    // The screen is retired with the copy it was read from: back to
    // Activity, with no page that names the other copy's contact 1.
    assert.equal(Boolean(app.button("Save")), false, "the page names the other copy's contact 1");
    assert.equal(Boolean(app.host.querySelector('input[aria-label="Name"]')), false);
    assert.equal(app.contactCalls.some(c => c.name === "rename"), false);
  } finally { await app.close(); }
});

test("real App: an action on an empty book is bound to the view it was shown under", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await contactsMode(app);
    await app.click("Add contact");
    await app.fill("Name", "Carol");
    await app.fill("Their contact card", "tscsv1carolcard");
    // Not read yet here: the book on screen is the one copy's, with nothing in it.
    app.replaceCopy();
    await app.click("Add");
    assert.equal(app.contactCalls.some(c => c.name === "add"), false, "the other copy is not given a contact");
    assert.deepEqual(refusedCalls(app), ["add"]);
  } finally { await app.close(); }
});

test("real App: the backup words and wallet file are the hold's wallet's, and the backup view closes for another", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const saved = [];
  app.wallet.saveKeyfile = async () => { saved.push(true); return { handed: true, stale: false }; };
  try {
    await app.activate("wallet-a");
    await app.click("Settings");
    await app.click("Hold for backup");
    await app.settle(() => {});
    assert.equal(Boolean(app.host.querySelector('section[aria-label="Your 12 backup words"]')), true);
    // Another copy is put in place before this tab has read it.
    app.replaceCopy();
    await app.click("Save wallet file");
    assert.deepEqual(saved, [], "the other copy's file is not saved for this hold");
    assert.deepEqual(refusedCalls(app), ["saveKeyfile"]);
    // Once read, the view is the other copy's: the words close, and a new
    // hold reads that copy's.
    await app.emit();
    assert.equal(Boolean(app.host.querySelector('section[aria-label="Your 12 backup words"]')), false, "the backup view closed");
    await app.click("Settings");
    assert.equal(Boolean(app.button("Hold for backup")), true);
    await app.click("Hold for backup");
    await app.settle(() => {});
    await app.click("Save wallet file");
    assert.deepEqual(saved, [true]);
  } finally { await app.close(); }
});

test("real App: a row's payment still being made in one copy of the wallet does not hold the rows of the copy read after it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  app.wallet.pay = () => new Promise(() => {});
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    await app.click("Slide to pay ₿ 5");
    assert.equal(Boolean(app.button("Slide to pay ₿ 5")), false, "no second slide in the copy paying it");
    app.replaceCopy();
    await app.emit();
    // The row stays open: the copy's own history lists it too.
    if (!app.button("Slide to pay ₿ 5")) await app.expand("Someone requests");
    assert.equal(Boolean(app.button("Slide to pay ₿ 5")), true, "the copy read since has paid nothing");
    assert.equal(Boolean(app.button("Sending…")), false);
  } finally { await app.close(); }
});

test("real App: Add and pay whose acceptance outlasts its copy of the wallet pays nothing from the copy put in place meanwhile", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  let attempts = 0;
  app.wallet.pay = () => { attempts++; return new Promise(() => {}); };
  let finish;
  app.wallet.contactBook.acceptIntroduction = () => new Promise(resolve => { finish = () => resolve(1); });
  try {
    await app.activate("wallet-a");
    await app.expand("Someone requests");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click("Slide to add and pay ₿ 5");
    app.replaceCopy();
    await app.settle(() => finish());
    await app.emit();
    // Whether its payment was refused by the wallet or never asked (the
    // screen retired as the copy was read), the copy put in place paid
    // nothing.
    assert.equal(attempts, 0, "the copy put in place paid nothing");
    assert.equal(app.contactCalls.filter(c => c.name === "pay").length, 0);
    if (!app.button("Slide to pay ₿ 5")) await app.expand("Someone requests");
    assert.equal(Boolean(app.button("Slide to pay ₿ 5")), true, "its row is payable");
    assert.equal(Boolean(app.button("Sending…")), false, "and its rows hold no payment");
  } finally { await app.close(); }
});

test("real App: Retry publication is asked of the wallet whose banner offered it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), publicationFailure: "The publisher refused the payment" });
  let retried = 0;
  app.wallet.retryPublication = async () => { retried++; };
  try {
    await app.activate("wallet-a");
    await app.emit();
    assert.equal(Boolean(app.button("Retry publication")), true);
    app.replaceCopy();
    await app.click("Retry publication");
    assert.equal(retried, 0, "the copy put in place publishes nothing");
    assert.deepEqual(refusedCalls(app), ["retryPublication"]);
  } finally { await app.close(); }
});

test("real App: a request a contact sent shows the contact's name, and is dismissed through the wallet", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.requested = [fromAlice];
  app.book.received = [{ contact: 1, contact_name: "Alice", hash: "ec5acb95af92c8d524b865fc7de6afb2bc29e1f16f6ce2dcadf57d3da6e3718b", amount: 5, memo: "lunch", received: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Alice requests/);
    assert.match(app.host.textContent, /lunch/);
    await app.expand("Alice requests");
    await app.click("Decline this request");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "dismissRequest").args), '["ec5acb95af92c8d524b865fc7de6afb2bc29e1f16f6ce2dcadf57d3da6e3718b"]');
    assert.match(app.host.textContent, /Alice requests/, "a declined request stays in history");
    assert.match(app.host.textContent, /Never paid/);
    assert.doesNotMatch(app.host.textContent, /Pay this request/);
  } finally { await app.close(); }
});

test("real App: Activity offers no Cancel for a request to a contact still pending, and says when a cancel fails", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [{ ...alice, pending: true }];
  app.book.sent = [{ contact: 1, contact_name: "Alice", request: "r", hash: "5b408a5ddbe47913c99fea462b41c506497a4ad81b15686c97695196f08680a5", address: "r", amount: 5, memo: "dinner", created: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /You asked Alice/);
    await app.click("You asked Alice, copy request");
    assert.equal(app.handedOut.at(-1), "r");
    assert.ok(app.copied.at(-1).endsWith("#pay=r"));
    // Copy works before Alice accepts; Cancel is available once she does.
    const expandable = () => [...app.host.querySelectorAll("button[aria-expanded]")].some(button => button.textContent.includes("You asked Alice"));
    assert.equal(expandable(), false, "the wallet refuses to cancel it while Alice is pending");
    assert.equal(app.button("Cancel the request for ₿ 5"), undefined);
    // Alice accepted; the wallet then cannot reach her courier.
    app.book.contacts = [alice];
    app.book.cancelFailure = new Error("courier unreachable");
    await app.emit();
    await app.expand("You asked Alice");
    await app.click("Cancel the request for ₿ 5");
    await tick();
    assert.match(app.host.textContent, /Could not cancel the request/);
    assert.doesNotMatch(app.host.textContent, /Cancelled/);
  } finally { await app.close(); }
});

test("real App: a request alice declined stays in history, greyed, until it is removed from view", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  app.book.sent = [{ contact: 1, contact_name: "Alice", request: "r", hash: "938c3cb5353d1ddb71a5061edd4df790a5f6b554652cb47689c2bfeb7bd46fe2", address: "r", amount: 5, memo: "dinner", created: 1_800_000_000, state: "declined", changed_at: 1_800_000_100 }];
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Alice deleted your request/);
    assert.match(app.host.textContent, /Never paid · dinner/);
    await app.expand("Alice deleted your request");
    await app.click("Remove from history");
    assert.doesNotMatch(app.host.textContent, /Alice deleted your request/);
    assert.equal(app.metadata.getItem("glass_hidden_requests"), '["938c3cb5353d1ddb71a5061edd4df790a5f6b554652cb47689c2bfeb7bd46fe2"]');
    assert.equal(app.contactCalls.length, 0, "hiding never changes the wallet");
  } finally { await app.close(); }
});

test("real App: one request two contacts sent is removed per contact, and its payment names neither", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  app.book.contacts = [alice, carol];
  const record = (contact, contact_name, state) => ({ id: `shared-hash-${contact}`, contact, contact_name, hash: "574229592de97e67832ef64738a816d2f01144ca0ab5b6a60276b7945795f23f", mailbox: "mailbox-of-shared-asks", amount: 5, memo: "lunch", received: 1_800_000_000, state, changed_at: 1_800_000_100 });
  app.book.received = [record(1, "Alice", "dismissed"), record(2, "Carol", "dismissed")];
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Alice requests/);
    assert.match(app.host.textContent, /Carol requests/);
    await app.expand("Alice requests");
    await app.click("Remove from history");
    assert.doesNotMatch(app.host.textContent, /Alice requests/);
    assert.match(app.host.textContent, /Carol requests/, "Carol's row of the same request stays");
    assert.equal(app.metadata.getItem("glass_hidden_requests"), '["shared-hash-1"]');
    // Paid, both records answer one payment, which names neither.
    app.book.received = [record(1, "Alice", "paid"), record(2, "Carol", "paid")];
    app.wallet.getHistory = async () => ({ transfers: [{ id: "1", coin: "c", direction: "OUTGOING", counterparty: "shared-asks", recipientMailbox: "mailbox-of-shared-asks", status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
      requested: [], sentRequests: [], receivedRequests: app.book.received, contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    assert.match(app.host.textContent, /Paid a request/);
    assert.doesNotMatch(app.host.textContent, /Paid (Alice|Carol)'s request/);
  } finally { await app.close(); }
});

test("real App: a request's payment that has left Activity's page does not label a later payment to its mailbox", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const rent = { id: "rent-hash-1", contact: 1, contact_name: "Alice", hash: "b7fb8e6b88c9a6b696cb1980c4b1d2bedefbefacf5c3176ba6fd33cb5f668017", mailbox: "mailbox-of-alice-asks", amount: 5, memo: "Rent", received: 1_800_000_000, state: "paid", changed_at: 1_800_000_100 };
  const later = { id: "2", coin: "d", direction: "OUTGOING", counterparty: "alice-asks", recipientMailbox: "mailbox-of-alice-asks", status: "COMPLETED", amount: 3, courier: "https://courier.test", created: "2026-11-16T00:00:00.000Z" };
  let shown;
  try {
    await app.activate("wallet-a");
    // The payment of Rent is the older of two to the mailbox, past the page.
    app.wallet.getHistory = async () => ({ transfers: [later], mailboxPayments: { "mailbox-of-alice-asks": 2 },
      requested: [], sentRequests: [], receivedRequests: [rent], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    shown = app.host.textContent;
  } finally { await app.close(); }
  assert.doesNotMatch(shown, /Paid Alice's request/, "the later payment is not Rent's");
  assert.match(shown, /Alice requests/, "Rent keeps its own row");
});

test("real App: a payment of a request names the contact the wallet recorded it went to, is not paid again, and remembers nobody", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  const listing = (request, from, fromName, contested) => ({ id: `${request}-hash-${from}`, request, hash: hex64(`${request}-hash`), from, fromName, address: request, amount: 5, memo: "lunch", timestamp: 1_800_000_000, paid: false, contested });
  const record = (request, contact, contact_name, contested) => ({ id: `${request}-hash-${contact}`, contact, contact_name, hash: hex64(`${request}-hash`), mailbox: `mailbox-of-${request}`, amount: 5, memo: "lunch", received: 1_800_000_000, state: "paid", changed_at: 1_800_000_100, contested });
  const payment = (request, payee) => ({ id: "1", coin: "c", direction: "OUTGOING", counterparty: request, recipientMailbox: `mailbox-of-${request}`, payee, status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" });
  // Alice's own request, which the wallet records went to her, then one
  // Alice and Carol both sent, which it records went to nobody, each paid
  // from Carol's row, as the wallet lists them, and settled. Neither paid a
  // contact's card, so the wallet pays neither again.
  for (const [requested, received, payee, title] of [
    [[listing("alice-asks-again", 1, "Alice", false)], [record("alice-asks-again", 1, "Alice", false)], 1, "Paid Alice's request"],
    [[listing("forwarded-asks", 1, "Alice", true), listing("forwarded-asks", 2, "Carol", true)], [record("forwarded-asks", 1, "Alice", true), record("forwarded-asks", 2, "Carol", true)], null, "Paid a request"],
  ]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.contacts = [alice, carol]; app.book.requested = requested;
    const paid = [];
    app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
    try {
      await app.activate("wallet-a");
      await app.expand(`${requested.at(-1).fromName} requests`);
      await app.click("Pay this request");
      await app.amountKey("5");
      await app.click("Slide to send");
      const { address } = requested[0];
      assert.equal(JSON.stringify(paid), JSON.stringify([{ to: address, amount: 5 }]));
      app.wallet.getHistory = async () => ({ transfers: [payment(address, payee)], requested: [], sentRequests: [], receivedRequests: received, contacts: app.book.contacts, introductions: [], publicationFailure: null });
      await app.emit();
      await app.click("Activity");
      await app.expand(title);
      assert.equal(app.button("Pay again"), undefined, title);
      assert.equal(app.metadata.getItem("glass_payees"), null, "this browser keeps no contact for a mailbox");
    } finally { await app.close(); }
  }
});

test("real App: a contact's new request to a mailbox paid before leaves the payment's name, and no Pay again opens its card", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, carol]; app.book.requested = [fromAlice];
  // Carol's invoice names the mailbox of the request of Alice's paid before.
  const parse = app.wallet.parseRequest;
  app.wallet.parseRequest = async value => value === "carol-forwards" ? { address: "carol-forwards", mailbox: "mailbox-of-alice-asks", courier: "https://courier.test" } : parse(value);
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  // The wallet recorded that the payment went to Alice, and pays it again
  // to nobody: it paid her request, not her card.
  const payment = { id: "1", coin: "c", direction: "OUTGOING", counterparty: "alice-asks", recipientMailbox: "mailbox-of-alice-asks", payee: 1, payAgainTo: null, status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" };
  const alices = (contested) => ({ id: "asked-hash-1", contact: 1, contact_name: "Alice", hash: "ec5acb95af92c8d524b865fc7de6afb2bc29e1f16f6ce2dcadf57d3da6e3718b", mailbox: "mailbox-of-alice-asks", amount: 5, memo: "lunch", received: 1_800_000_000, state: "paid", changed_at: 1_800_000_100, contested });
  const carols = (contested) => ({ id: "forwarded-hash-2", contact: 2, contact_name: "Carol", hash: "b49ed07823a771fea46dc17d8f5b1e1a299cd68cdd96cca6c6c85e83eece7997", mailbox: "mailbox-of-alice-asks", amount: 7, memo: "more", received: 1_800_000_200, state: "open", changed_at: 1_800_000_200, contested });
  const forwarded = (contested) => ({ id: "forwarded-hash-2", request: "carol-forwards", hash: "b49ed07823a771fea46dc17d8f5b1e1a299cd68cdd96cca6c6c85e83eece7997", from: 2, fromName: "Carol", address: "carol-forwards", amount: 7, memo: "more", timestamp: 1_800_000_200, paid: false, contested });
  const history = (requested, receivedRequests) => async () => ({ transfers: [payment], requested, sentRequests: [], receivedRequests, contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const shown = [], again = [];
  const look = async (title) => {
    shown.push(app.host.textContent);
    await app.expand(title);
    again.push(Boolean(app.button("Pay again")));
    await app.expand(title);
  };
  try {
    await app.activate("wallet-a");
    await app.expand("Alice requests");
    await app.click("Pay this request");
    await app.amountKey("5");
    await app.click("Slide to send");
    app.book.requested = [];
    app.wallet.getHistory = history([], [alices(false)]);
    await app.emit();
    await app.click("Activity");
    await look("Paid Alice's request");
    // Carol sends a new invoice to that mailbox: the records there are
    // contested now.
    app.wallet.getHistory = history([forwarded(true)], [alices(true), carols(true)]);
    await app.emit();
    await look("Paid Alice's request");
    // Alice's record has left the wallet's history, and Carol's request is
    // the only one at that mailbox.
    app.wallet.getHistory = history([forwarded(false)], [carols(false)]);
    await app.emit();
    await look("Paid Alice");
  } finally { await app.close(); }
  assert.match(shown[0], /Paid Alice's request/);
  assert.match(shown[1], /Paid Alice's request/, "the payment keeps its name");
  assert.match(shown[2], /Paid Alice/);
  for (const text of shown) assert.doesNotMatch(text, /Paid Carol|Paid a request/);
  assert.deepEqual(again, [false, false, false], "a payment of a request is paid again to nobody");
  assert.deepEqual(paid.map(({ to }) => to), ["alice-asks"]);
});

test("real App: a stranger's invoice one contact passed on is named for that contact, and never pays again to its card, also once contested", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, carol];
  // Carol alone passes on a stranger's invoice.
  const passedOn = { id: "invoice-hash-2", request: "strangers-invoice", hash: "c4df8681ea0255f4de5710fb65e77171c026d7786dcc0b1defdeb16d245f4518", from: 2, fromName: "Carol", address: "strangers-invoice", amount: 5, memo: "shop", timestamp: 1_800_000_000, paid: false, contested: false };
  app.book.requested = [passedOn];
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  // The wallet recorded that the payment went to Carol, who asked, and pays
  // it again to nobody: the mailbox is no contact's card.
  const payment = { id: "1", coin: "c", direction: "OUTGOING", counterparty: "strangers-invoice", recipientMailbox: "mailbox-of-strangers-invoice", payee: 2, payAgainTo: null, status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" };
  const carols = (contested) => ({ id: "invoice-hash-2", contact: 2, contact_name: "Carol", hash: "c4df8681ea0255f4de5710fb65e77171c026d7786dcc0b1defdeb16d245f4518", mailbox: "mailbox-of-strangers-invoice", amount: 5, memo: "shop", received: 1_800_000_000, state: "paid", changed_at: 1_800_000_100, contested });
  const alices = { id: "more-hash-1", contact: 1, contact_name: "Alice", hash: "41ef99bfa5dc375751e45e4d1d493618d7233e1628df04d16a6657289310098c", mailbox: "mailbox-of-strangers-invoice", amount: 3, memo: "more", received: 1_800_000_200, state: "open", changed_at: 1_800_000_200, contested: true };
  const history = (requested, receivedRequests) => async () => ({ transfers: [payment], requested, sentRequests: [], receivedRequests, contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const shown = [], again = [];
  try {
    await app.activate("wallet-a");
    await app.expand("Carol requests");
    await app.click("Pay this request");
    await app.amountKey("5");
    await app.click("Slide to send");
    app.book.requested = [];
    app.wallet.getHistory = history([], [carols(false)]);
    await app.emit();
    await app.click("Activity");
    shown.push(app.host.textContent);
    await app.expand("Paid Carol's request");
    again.push(Boolean(app.button("Pay again")));
    await app.expand("Paid Carol's request");
    // Alice sends a request to that mailbox too: it is contested now.
    app.wallet.getHistory = history([], [carols(true), alices]);
    await app.emit();
    shown.push(app.host.textContent);
    await app.expand("Paid Carol's request");
    again.push(Boolean(app.button("Pay again")));
  } finally { await app.close(); }
  for (const text of shown) assert.match(text, /Paid Carol's request/, "Carol asked for it");
  assert.deepEqual(again, [false, false], "no Pay again opens Carol's card");
  assert.deepEqual(paid.map(({ to }) => to), ["strangers-invoice"]);
});

test("real App: pending outgoing rows show each recipient and amount", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const payment = { direction: "OUTGOING", status: "PENDING", created: "2026-11-15T00:00:00.000Z" };
  const transfers = [
    { ...payment, id: "1", coin: "a", payee: 1, counterparty: "alice-card", amount: 2 },
    { ...payment, id: "2", coin: "b", counterparty: "1234567890abcdefghij0987654321", amount: 3 },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.click("Activity");
    const rows = [...app.host.querySelectorAll("li")].map(row => row.textContent);
    assert.ok(rows.some(text => text.includes("Pending to Alice") && text.includes("-₿ 2")));
    assert.ok(rows.some(text => text.includes("Pending to 1234567890…0987654321") && text.includes("-₿ 3")));
  } finally { await app.close(); }
});

test("real App: a payment to a contact's card is paid again at the card the contact holds now", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const paid = [];
  app.wallet.pay = async (to, amount) => { paid.push({ to, amount }); };
  // The wallet pays it again to Alice: it paid her card.
  const payment = { id: "2", coin: "d", direction: "OUTGOING", counterparty: "alice-card", recipientMailbox: "mailbox-of-alice-card", payee: 1, payAgainTo: 1, status: "COMPLETED", amount: 2, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" };
  const payAgain = async () => {
    await app.click("Activity");
    await app.expand("Paid Alice");
    await app.click("Pay again");
    await app.amountKey("2");
    await app.click("Slide to send");
  };
  try {
    await app.activate("wallet-a");
    app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await payAgain();
    // Alice moves to a new card; the payment paid her earlier one.
    app.book.contacts = [{ ...alice, card: "alice-new-card" }];
    await app.emit();
    await payAgain();
  } finally { await app.close(); }
  assert.deepEqual(paid.map(({ to }) => to), ["alice-card", "alice-new-card"]);
});

test("real App: a contact id an earlier version remembered at a mailbox names nobody", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_payees", JSON.stringify({ "mailbox:mailbox-of-settled-forwarded": 2 }));
  } });
  app.book.contacts = [alice, carol];
  let again, shown;
  try {
    await app.activate("wallet-a");
    // The wallet recorded that the payment went to nobody.
    app.wallet.getHistory = async () => ({ transfers: [{ id: "1", coin: "c", direction: "OUTGOING", counterparty: "settled-forwarded", recipientMailbox: "mailbox-of-settled-forwarded", payee: null, status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
      requested: [], sentRequests: [], receivedRequests: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    shown = app.host.textContent;
    await app.expand("Sent");
    again = Boolean(app.button("Pay again"));
  } finally { await app.close(); }
  assert.doesNotMatch(shown, /Carol/);
  assert.equal(again, false, "no Pay again opens Carol's card");
});

test("real App: a name another tab gives a mailbox survives a refresh where the wallet names nobody there", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  const record = (contact, contact_name) => ({ id: `forwarded-hash-${contact}`, contact, contact_name, hash: "b49ed07823a771fea46dc17d8f5b1e1a299cd68cdd96cca6c6c85e83eece7997", mailbox: "mailbox-of-forwarded", amount: 5, memo: "lunch", received: 1_800_000_000, state: "dismissed", changed_at: 1_800_000_100, contested: true });
  const payment = { id: "1", coin: "c", direction: "OUTGOING", counterparty: "forwarded", recipientMailbox: "mailbox-of-forwarded", payee: null, status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" };
  // An earlier version remembered Carol at the mailbox.
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_payees", JSON.stringify({ "mailbox:mailbox-of-forwarded": 2 }));
  } });
  app.book.contacts = [alice, carol];
  let stored, shown;
  try {
    await app.activate("wallet-a");
    // Another tab names the mailbox; this one has not heard of it yet when
    // the wallet, whose records there are contested, names nobody there.
    const other = createWalletMetadata({ scope: ["app-test"], storage: {
      getItem: key => app.stored.get(key) ?? null,
      setItem: (key, value) => app.stored.set(key, value),
      removeItem: key => app.stored.delete(key),
    } });
    other.activate("wallet-a");
    other.setItem("glass_payees", JSON.stringify({ "mailbox:mailbox-of-forwarded": "name:Shop" }));
    app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], sentRequests: [], receivedRequests: [record(1, "Alice"), record(2, "Carol")], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    const key = [...app.stored.keys()].find(key => key.includes('"glass_payees"'));
    await app.settle(() => window.dispatchEvent(new window.StorageEvent("storage", { key })));
    stored = JSON.parse(app.metadata.getItem("glass_payees") ?? "{}");
    await app.click("Activity");
    shown = app.host.textContent;
  } finally { await app.close(); }
  assert.deepEqual(stored, { "mailbox:mailbox-of-forwarded": "name:Shop" }, "the name stays");
  assert.match(shown, /Paid Shop/);
});

test("real App: switching wallets leaves the next wallet's payees as they are", async () => {
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  const record = (contact, contact_name) => ({ id: `forwarded-hash-${contact}`, contact, contact_name, hash: "b49ed07823a771fea46dc17d8f5b1e1a299cd68cdd96cca6c6c85e83eece7997", mailbox: "mailbox-of-forwarded", amount: 5, memo: "lunch", received: 1_800_000_000, state: "dismissed", changed_at: 1_800_000_100, contested: true });
  const kept = { "mailbox:mailbox-of-forwarded": 2, "mailbox:mailbox-of-labelled": "name:Shop" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-b");
    metadata.setItem("glass_payees", JSON.stringify(kept));
  } });
  app.book.contacts = [alice, carol];
  // Wallet A's records at a mailbox are contested; wallet B's book has not
  // been read yet when B's payees load.
  app.book.received = [record(1, "Alice"), record(2, "Carol")];
  let stored;
  try {
    await app.activate("wallet-a");
    app.book.received = [];
    await app.activate("wallet-b");
    stored = JSON.parse(app.metadata.getItem("glass_payees") ?? "{}");
  } finally { await app.close(); }
  assert.deepEqual(stored, kept);
});

test("real App: paying a contact's request offers to tell them, and keeps their name on the payment", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.requested = [fromAlice];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, amount, tell: options.tellSender }); };
  try {
    await app.activate("wallet-a");
    await app.expand("Alice requests");
    await app.click("Pay this request");
    assert.ok(app.button("Tell Alice it was me"), "a request from a contact says who paid, by default");
    await app.amountKey("5");
    await app.click("Slide to send");
    assert.equal(JSON.stringify(paid), '[{"to":"alice-asks","amount":5,"tell":true}]');
    app.book.requested = [];
    // The wallet recorded that the payment went to Alice.
    app.wallet.getHistory = async () => ({ transfers: [{ id: "1", coin: "c", direction: "OUTGOING", counterparty: "alice-asks", recipientMailbox: "mailbox-of-alice-asks", payee: 1, status: "COMPLETED", amount: 5, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
      requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    assert.match(app.host.textContent, /Paid Alice/, "the request is gone, the payee's name stays");
  } finally { await app.close(); }
});

test("real App: paying a contact's card names them in Activity, and tells them who paid by default", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, amount, tell: options.tellSender }); };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2"); await app.click("Slide to send");
    assert.equal(JSON.stringify(paid), '[{"to":"alice-card","amount":2,"tell":true}]');
    // The wallet names the holder of the card paid.
    app.wallet.getHistory = async () => ({ transfers: [{ id: "2", coin: "d", direction: "OUTGOING", counterparty: "alice-card", recipientMailbox: "mailbox-of-alice-card", payee: 1, status: "COMPLETED", amount: 2, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
      requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    assert.match(app.host.textContent, /Paid Alice/);
  } finally { await app.close(); }
});

test("real App: a payment to a contact's address through another mailbox is not named as theirs", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  try {
    await app.activate("wallet-a");
    app.wallet.getHistory = async () => ({ transfers: [{ id: "3", coin: "e", direction: "OUTGOING", counterparty: "alice-card", recipientMailbox: "mailbox-of-stranger", status: "COMPLETED", amount: 2, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
      requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, /Paid Alice/);
    assert.match(app.host.textContent, /Sent/);
    assert.equal(app.button("Pay again"), undefined);
  } finally { await app.close(); }
});

test("real App: a contact's request naming an address this wallet gave another contact does not relabel what it received", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const mallory = { ...alice, id: 2, name: "Mallory", card: "mallory-card", requests: [] };
  app.book.contacts = [{ ...alice, requests: [{ request: "to-alice", hash: "8fd87dd6b6cd89179e225c6f31477e692f77da77b0da0809b5f79613345c915f", amount: 3, memo: null }] }, mallory];
  const parse = app.wallet.parseRequest;
  app.wallet.parseRequest = async value => value === "mallory-asks" ? { address: "to-alice", mailbox: "mailbox-of-mallory", courier: "https://courier.test" } : parse(value);
  const received = { id: "4", coin: "f", direction: "INCOMING", counterparty: "to-alice", status: "COMPLETED", amount: 3, courier: null, created: "2026-11-15T00:00:00.000Z" };
  try {
    await app.activate("wallet-a");
    app.wallet.getHistory = async () => ({ transfers: [received], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    assert.match(app.host.textContent, /Received from Alice/);
    app.wallet.getHistory = async () => ({ transfers: [received], requested: [{ request: "mallory-asks", hash: "da7c3b974fc2872e32b0d6f9a8f6e8db8a3b7ef1597b2fbdaecd6d419b23dfa2", from: 2, fromName: "Mallory", address: "to-alice", amount: 3, memo: null, timestamp: 1_800_000_000, paid: false }], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    assert.match(app.host.textContent, /Received from Alice/);
    assert.doesNotMatch(app.host.textContent, /Received from Mallory/);
  } finally { await app.close(); }
});

test("real App: what older builds kept for contacts is never read or shown", async () => {
  const app = await harness({ initiallyActive: "wallet-a", seed({ stored, metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_payees", "{}");
    stored.set("glass_contacts", JSON.stringify({ old: { name: "Old Friend", request: "old-card" } }));
    stored.set("glass_contact_card", JSON.stringify({ request: "old-card", name: "Old me" }));
  } });
  try {
    await contactsMode(app);
    assert.doesNotMatch(app.host.textContent, /Old Friend/);
    assert.match(app.host.textContent, /No contacts yet/);
    await app.activate("wallet-a");
    await act(async () => { await app.wallet.cleanupMetadata(); await tick(); });
    assert.equal(app.stored.has("glass_contacts"), false, "the old contact book is dropped");
    assert.equal(app.stored.has("glass_contact_card"), false);
  } finally { await app.close(); }
});

test("real App: Create shows no receiving address unless the wallet is taken as the user's", async () => {
  for (const outcome of ["taken", "not taken"]) {
    const app = await harness({ newWallet: true });
    const offered = async () => {
      const copy = app.button("Copy link");
      if (!copy || copy.disabled) return "";
      await app.click("Copy link");
      return app.copied.at(-1) ?? "";
    };
    try {
      // The wallet made ahead is still being taken when the wallet shows.
      let settle;
      app.wallet.takeWallet = () => new Promise((resolve, reject) => { settle = { resolve, reject }; });
      await app.click("Create new wallet");
      await app.activate("new-wallet");
      await app.click("Request");
      assert.doesNotMatch(await offered(), /any-new-wallet/, "no address while the take is pending");
      if (outcome === "taken") {
        await app.settle(() => settle.resolve(true));
        assert.match(await offered(), /any-new-wallet/, "Copy becomes available once the wallet is verified");
      } else {
        // Its unused mark could not be read or cleared: a restore in
        // another tab may still replace this wallet.
        await app.settle(() => settle.reject(new Error("The unused mark could not be cleared")));
        assert.doesNotMatch(await offered(), /any-new-wallet/);
      }
    } finally { await app.close(); }
  }
});

test("real App: a stored wallet still marked unused shows the login, and Create takes it", async () => {
  const app = await harness({ unusedStored: true });
  try {
    assert.ok(app.button("Create new wallet"), "the login shows, not the wallet");
    let taken = 0;
    app.wallet.takeWallet = async () => { taken += 1; return true; };
    await app.click("Create new wallet");
    await app.activate("unused-wallet");
    assert.equal(taken, 1);
    assert.ok(!app.button("Create new wallet"));
  } finally { await app.close(); }
});

test("real App: the gift landing over a wallet still marked unused outlives a reload", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  // The link was read and taken out of the address bar; this tab kept its secret.
  const app = await harness({ unusedStored: true, giftSecret: SECRET, seed: ({ session }) => session.setItem("glass_gift_landing", SECRET) });
  try {
    assert.match(app.host.textContent, /You've been sent a gift/, "the landing shows, not the login");
    assert.equal(app.session.getItem("glass_gift_landing"), SECRET, "and keeps the secret for the next reload");
  } finally { await app.close(); }
});

test("real App: a gift a restore puts back in this tab shows at once", async () => {
  const givenGifts = [];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  try {
    await app.activate("wallet-a");
    assert.doesNotMatch(app.host.textContent, /Gift received/);
    // The merge stored a claimed gift and refreshed the metadata; no storage event comes in this tab.
    givenGifts.push({ id: "restored", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "claimed" });
    await app.settle(() => app.metadata.refresh());
    assert.match(app.host.textContent, /Gift received/);
  } finally { await app.close(); }
});

test("real App: a wallet whose mark stands but whose copy cannot be written shows the login in place, unopened", async () => {
  // An earlier build's wallet, no copy of the mark: the mark stands, and the
  // copy could not be written, so the adapter still counts it as taken.
  const app = await harness({ markStands: true, unlockStored: () => assert.fail("the unused wallet is not unlocked") });
  try {
    await app.settle(() => {});
    assert.ok(app.button("Create new wallet"), "the login shows, with no load again");
  } finally { await app.close(); }
});

test("real App: a gift link opened where the login shows in place is claimed once Create opens the wallet", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  const app = await harness({ markStands: true, giftSecret: SECRET, seed: ({ session }) => session.setItem("glass_gift_landing", SECRET), unlockStored: () => assert.fail("the unused wallet is not unlocked") });
  try {
    await app.settle(() => {});
    assert.ok(app.button("Create new wallet"), "the login shows in place");
    assert.deepEqual(app.wallet.claimed, []);
    await app.click("Create new wallet");
    await app.activate("new-wallet");
    await app.settle(() => {});
    assert.deepEqual(app.wallet.claimed, [SECRET]);
    assert.doesNotMatch(app.host.textContent, /Opening your gift/);
  } finally { await app.close(); }
});

test("real App: a copy left standing whose mark is gone, and that cannot be set to taken, opens the wallet in place", async () => {
  let unlocks = 0;
  const app = await harness({ unusedStored: true, markGone: true, unlockStored: () => { unlocks += 1; return Promise.resolve({ unlocked: true }); } });
  try {
    await app.settle(() => {});
    assert.equal(unlocks, 1);
    assert.ok(!app.button("Create new wallet"), "the wallet shows");
  } finally { await app.close(); }
});

test("real App: a gift is removed only once its removal is saved for the backup", async () => {
  const givenGifts = [{ id: "g1", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "claimed" }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  try {
    await app.activate("wallet-a");
    app.blockRemovedGiftWrites();
    await app.expand("Gift received");
    await app.click("Remove");
    await app.settle(() => {});
    assert.equal(givenGifts.length, 1, "the gift stays while its removal cannot be saved");
    assert.match(app.host.textContent, /Could not remove the gift/);
    app.blockRemovedGiftWrites(false);
    await app.expand("Gift received");
    await app.click("Remove");
    await app.settle(() => {});
    assert.equal(givenGifts.length, 0);
    assert.equal(app.metadata.getItem("glass_removed_gifts"), '["gift-address"]');
  } finally { await app.close(); }
});

test("real App: a gift saved before records carried an address is marked at its secret's address, and a failed local removal says so", async () => {
  const SECRET = "0123456789abcdef0123456789abcdef";
  const givenGifts = [{ id: "legacy", secret: SECRET, created: new Date().toISOString(), amount: 5, status: "claimed" }];
  // `removeFails`: the gift store's own write is refused.
  givenGifts.removeFails = true;
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  try {
    await app.activate("wallet-a");
    await app.expand("Gift received");
    await app.click("Remove");
    await app.settle(() => {});
    assert.equal(givenGifts.length, 1);
    assert.match(app.host.textContent, /Could not remove the gift/);
    // The list is as it was (none), so the backup keeps the gift still shown here.
    assert.equal(app.metadata.getItem("glass_removed_gifts"), null);
    assert.doesNotMatch(app.host.textContent, /may leave this gift out/);
    givenGifts.removeFails = false;
    await app.expand("Gift received");
    await app.click("Remove");
    await app.settle(() => {});
    assert.equal(givenGifts.length, 0);
    assert.equal(app.metadata.getItem("glass_removed_gifts"), JSON.stringify([`addr-${SECRET}`]));
  } finally { await app.close(); }
});

test("real App: a failed gift removal at the marker cap puts the whole list back", async () => {
  const givenGifts = [{ id: "g1", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "claimed" }];
  givenGifts.removeFails = true;
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  // As many markers as are kept: the new one pushes the oldest out.
  const full = JSON.stringify(Array.from({ length: 200 }, (_, i) => `removed-${i}`));
  try {
    await app.activate("wallet-a");
    await app.metadata.bind().transact((view) => view.setItem("glass_removed_gifts", full));
    await app.expand("Gift received");
    await app.click("Remove");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Could not remove the gift/);
    assert.equal(app.metadata.getItem("glass_removed_gifts"), full, "the marker pushed out is back");
  } finally { await app.close(); }
});

test("real App: a gift not claimed in 7 days stays in Activity with its actions; a claimed one that old goes", async () => {
  const old = new Date(Date.now() - 30 * 24 * 3600 * 1000).toISOString();
  const givenGifts = [
    { id: "waiting", secret: "0123456789abcdef0123456789abcdef", address: "waiting-address", created: old, amount: 5, status: "ready" },
    { id: "done", secret: "fedcba9876543210fedcba9876543210", address: "done-address", created: old, amount: 7, status: "claimed" },
  ];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Gift link/);
    assert.match(app.host.textContent, /Not claimed in 7 days: its link may no longer work\./);
    assert.doesNotMatch(app.host.textContent, /Gift received/);
    await app.expand("Gift link");
    assert.ok(app.button("Remove"));
  } finally { await app.close(); }
});

test("real App: a gift shows the status the wallet carries for it over the one stored here", async () => {
  const gift = { id: "g1", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "ready" };
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], carriedGifts: [{ secret: gift.secret, status: "claimed" }] });
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Gift received/);
    await app.expand("Gift received");
    assert.equal(app.button("Gift link"), undefined, "a claimed gift's link is not offered");
  } finally { await app.close(); }
});

test("real App: a gift removed while the wallet is opening is marked for the backup once it opens", async () => {
  const givenGifts = [{ id: "g1", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "claimed" }];
  // No wallet metadata bound yet: the wallet is still opening.
  const app = await harness({ givenGifts });
  try {
    assert.equal(app.metadata.identity, null);
    await app.expand("Gift received");
    await app.click("Remove");
    assert.equal(givenGifts.length, 1, "nothing is removed before there is a wallet to mark it in");
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.equal(givenGifts.length, 0);
    assert.equal(app.metadata.getItem("glass_removed_gifts"), '["gift-address"]');
  } finally { await app.close(); }
});

test("real App: Request checks once where the unlock ended with no wallet open", async () => {
  // Another tab removed the wallet during startup: the unlock settles, and
  // nothing was opened.
  const app = await harness({ initiallyActive: "wallet-a", unlockStored: async () => ({ unlocked: false }) });
  try {
    let checks = 0;
    const check = app.wallet.checkStored;
    // (Bounded, so that a check that keeps coming back ends.)
    app.wallet.checkStored = () => {
      if (++checks > 20) throw new Error("The stored wallet is checked without end");
      return check();
    };
    await app.click("Request");
    assert.ok(checks >= 1 && checks <= 4, `Request checked the stored wallet ${checks} times`);
    assert.equal(app.button("Copy link").disabled, true);
    assert.equal(app.copied.length, 0);
  } finally { await app.close(); }
});

test("real App: a refused payment's Queue is retired once another copy of the wallet is read, and queues nothing there", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pay = async () => { throw paymentFailure("not in the ledger yet"); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payTo("payee"); await app.amountKey("5"); await app.click("Slide to send");
    await app.click("Activity");
    const queue = app.button("Queue");
    assert.ok(queue, "a failed send offers Queue");
    app.replaceCopy();
    await app.emit();
    assert.equal(Boolean(app.button("Queue")), false, "the banner is retired with the copy it was raised for");
    // A Queue pressed in between, as from a stale handler, writes nothing.
    await app.settle(() => queue.click());
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), []);
  } finally { await app.close(); }
});

// Another copy of the wallet (the same seed, a new keyfile instance) put in
// place while Send is open: what Send shows was read from the copy it was
// opened for, and nothing it slides for is made in another.
test("real App: an open Send pays nothing from another copy of the wallet put in place before its payee is decided", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let paid = 0;
  app.wallet.pay = async () => { paid++; };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    // Before the payee is read, another tab restores the same words.
    app.replaceCopy();
    await app.payTo("payee"); await app.amountKey("5");
    await app.settle(() => {});
    // The wallet refused the read as changed: Send does not take it for an
    // anonymous payee in whichever copy is open.
    assert.match(app.host.textContent, /This wallet was replaced/);
    if (app.button("Slide to send")) await app.click("Slide to send");
    assert.equal(paid, 0, "nothing paid from the copy put in place");
    assert.equal(app.contactCalls.filter((c) => c.name === "recipient").length, 0, "the other copy decided nothing");
    // Once read, the screen is the other copy's: Send is retired.
    await app.emit();
    assert.equal(Boolean(app.button("Slide to send")), false);
    assert.equal(paid, 0);
  } finally { await app.close(); }
});

test("real App: a Gift confirmed from Send opened for one copy of the wallet is not given from another", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let given = 0;
  app.wallet.giveGift = async () => { given++; return "secret"; };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.amountKey("5");
    await app.click("Gift");
    // Another copy replaces the one this Send was opened for.
    app.replaceCopy();
    await app.click("Slide to fund gift");
    await app.settle(() => {});
    assert.equal(given, 0, "nothing given from the copy read since");
  } finally { await app.close(); }
});

test("real App: a batch refused after Send closed, as a disclosure changed, has every payee decided again before its next slide", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.book.contacts = [alice];
  let refuse;
  app.wallet.payMany = () => new Promise((_, reject) => { refuse = () => reject(Object.assign(paymentFailure("Who is told or whether your card goes has changed; nothing was sent"), { disclosureChanged: true })); });
  const asked = [];
  const recipient = app.wallet.contactBook.recipient;
  app.wallet.contactBook.recipient = async (request) => { asked.push(request); return recipient(request); };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2");
    await app.settle(() => {});
    await app.click("Add another payee");
    await app.payTo("payee"); await app.amountKey("3");
    await app.settle(() => {});
    await app.click("Slide to send 2 payments");
    await app.finishSendTransition();
    await app.settle(() => refuse());
    asked.length = 0;
    await app.click("Review payment");
    await app.settle(() => {});
    // Both payees are read again as Send reopens, the one not on the pad
    // included, so its Tell is the wallet's decision now, not the slide's.
    const reasked = new Set(asked);
    assert.ok(reasked.has("alice-card") && reasked.has("payee"), `every payee decided again: ${[...reasked]}`);
  } finally { await app.close(); }
});

test("real App: Add and pay pays the request as the new contact's, which must still be open", async () => {
  for (const amount of [5, null]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.introductions = introducedBy([asking({ amount })]);
    const listed = [];
    app.wallet.pay = async (to, sats, options = {}) => { listed.push(options.reviewed?.listed ?? null); };
    try {
      await app.activate("wallet-a");
      await app.expand("Someone requests");
      await app.click("Add them as a contact");
      await app.fill("Name", "Dana");
      if (amount) {
        await app.click("Slide to add and pay ₿ 5");
      } else {
        await app.click([...app.host.querySelectorAll("form button")].find((b) => /pay/i.test(b.textContent)) ?? "Add and pay");
        await app.settle(() => {});
        await app.amountKey("3"); await app.click("Slide to send");
      }
      await app.settle(() => {});
      assert.equal(JSON.stringify(listed), JSON.stringify([{ received: { contact: 1, hash: asking().hash } }]), `the contact's request record, ${amount ? "slid for" : "on the pad"}`);
    } finally { await app.close(); }
  }
});

test("real App: a queued payment reviewed in a copy of the wallet since replaced is reviewed afresh, under its queue id", async () => {
  const reviewed = { id: "q-one", to: "payee", amount: 5, disclosure: { tell: null, attach: false }, view: { identity: "wallet-a", instance: "copy-1", generation: 1 }, requireUnpaid: false, listed: null };
  const payment = { id: "q-one", address: "payee", amount: 5, reviewed, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  const paid = [];
  app.wallet.pay = async (to, amount, options = {}) => { paid.push(options.reviewed); };
  try {
    await app.activate("wallet-a");
    // The same words restored in another tab: the queue is kept.
    app.replaceCopy();
    await app.emit();
    await app.click("Queued payment"); await app.click("Send again");
    await app.settle(() => {});
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.equal(paid.length, 1, "paid in the copy open now");
    assert.equal(paid[0].id, "q-one", "under the queue's id, so a copy that paid it is not paid twice");
    assert.equal(paid[0].view.instance, "copy-2");
  } finally { await app.close(); }
});

test("real App: a payment refused over an interrupted one closes Send, so it cannot be slid for again", async () => {
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true });
  app.wallet.getBalance = async () => ({ available: 50 });
  let attempts = 0;
  app.wallet.pay = async () => {
    attempts++;
    throw Object.assign(paymentFailure("an earlier payment was interrupted after it was signed", "not-made"), { paymentInterrupted: true, interruptedIds: [0] });
  };
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    // Refused before Send has left: it does not offer the slide again.
    await app.click("Slide to send");
    await app.settle(() => {});
    if (app.button("Slide to send")) await app.click("Slide to send");
    assert.equal(attempts, 1, "the wallet's one refusal is not followed by a second slide");
    assert.match(app.host.textContent, /Check Activity before sending again/);
  } finally { await app.close(); }
});

test("real App: a request the wallet cannot say the state of reads Status unavailable, never Open", async () => {
  const { paid: _paid, ...asked } = { ...request("asked-request", "LUNCH", 7), address: "asked-request" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify([asked]));
  } });
  let status = { received: 7, payments: [{ id: 1, amount: 7 }], pending: 0, status: "paid" };
  app.wallet.requestStatusOf = (r) => (r === asked.request ? status : { received: 0, payments: [], pending: 0, status: "open" });
  try {
    await app.activate("wallet-a");
    await app.emit();
    assert.match(app.host.textContent, /Request paid/);
    // The next read of it fails: nothing in the history changed.
    status = null;
    await app.emit();
    assert.match(app.host.textContent, /Status unavailable/);
    assert.doesNotMatch(app.host.textContent, /Open/, "not called open for want of an answer");
    status = { received: 0, payments: [], pending: 0, status: "open" };
    await app.emit();
    assert.match(app.host.textContent, /Open/, "open when the wallet says so");
    // The whole read fails: the row does not keep its last answer.
    const requestStatus = app.wallet.requestStatus;
    app.wallet.requestStatus = async () => { throw new Error("The wallet could not be read"); };
    await app.emit();
    assert.match(app.host.textContent, /Status unavailable/);
    assert.doesNotMatch(app.host.textContent, /Open/, "not the Open it last read");
    app.wallet.requestStatus = requestStatus;
    await app.emit();
    assert.match(app.host.textContent, /Open/);
  } finally { await app.close(); }
});

test("real App: a funded gift keeps its link after newer transfers push its payment off Activity's page", async () => {
  const secret = "e".repeat(32);
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  const funding = { id: "1", direction: "OUTGOING", counterparty: `addr-${secret}`, amount: 5, status: "COMPLETED", created: "2026-11-27T00:00:00.000Z" };
  let transfers = [funding];
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), transfers });
  // The wallet's whole history holds its payment throughout.
  app.wallet.fundedGifts = [`addr-${secret}`];
  const link = () => [...app.host.querySelectorAll("button")].some((b) => b.getAttribute("aria-label") === "Gift link");
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.expand("Gift");
    assert.equal(link(), true, "funded: its payment is listed");
    // Twenty newer transfers: Activity lists the newest twenty, without it.
    transfers = Array.from({ length: 20 }, (_, i) => ({ id: String(100 + i), direction: "INCOMING", counterparty: `other-${i}`, amount: 1, status: "COMPLETED", created: "2026-11-28T00:00:00.000Z" }));
    await app.emit();
    if (!link()) await app.expand("Gift");
    assert.equal(link(), true, "still funded, though its payment is no longer listed");
    assert.doesNotMatch(app.host.textContent, /payment has not shown yet/);
  } finally { await app.close(); }
});

test("real App: a funded gift whose payment is past Activity's page on the first load offers its link", async () => {
  const secret = "f".repeat(32);
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  // Activity lists twenty newer transfers; the wallet's whole history also
  // holds the gift's payment, at the twenty-first.
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), transfers: Array.from({ length: 20 }, (_, i) => ({ id: String(100 + i), direction: "INCOMING", counterparty: `other-${i}`, amount: 1, status: "COMPLETED", created: "2026-11-28T00:00:00.000Z" })) });
  app.wallet.fundedGifts = [`addr-${secret}`];
  const link = () => [...app.host.querySelectorAll("button")].some((b) => b.getAttribute("aria-label") === "Gift link");
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    await app.expand("Gift");
    assert.equal(link(), true, "the wallet's whole history says it was paid");
    assert.doesNotMatch(app.host.textContent, /payment has not shown yet/);
  } finally { await app.close(); }
});

for (const outcome of ["returned", "claimed", "failed"]) {
  test(`real App: Activity confirms taking back a funded gift (${outcome})`, async () => {
    const secret = "e".repeat(32);
    const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", status: "ready", created: new Date().toISOString() };
    const other = { ...gift, id: "gift-other", secret: "c".repeat(32), address: `addr-${"c".repeat(32)}`, owner: "wallet-b", amount: 7 };
    const app = await harness({ initiallyActive: "wallet-a", givenGifts: [other, gift] });
    let finish;
    app.wallet.claimGift = (value, onProgress) => {
      assert.equal(value, secret);
      onProgress("waiting");
      return new Promise((resolve, reject) => {
        finish = () => outcome === "failed" ? reject(new Error("Courier unavailable")) : resolve({ alreadyReceived: outcome === "claimed" });
      });
    };
    try {
      await app.activate("wallet-a");
      await app.expand("₿ 7");
      assert.equal(app.button("Take back"), undefined);
      await app.expand("₿ 5");
      await app.click("Take back");
      assert.equal(finish, undefined, "first tap asks for confirmation");
      await app.click("Cancel");
      await app.click("Take back");
      await app.click("Confirm take back");
      assert.equal(app.button("Take back").disabled, true);
      assert.match(app.host.textContent, /Waiting to take back the gift/);
      await app.settle(finish);
      if (outcome === "failed") {
        assert.match(app.host.textContent, /Could not take back the gift/);
        assert.equal(app.button("Take back").disabled, false);
        assert.equal(gift.status, "ready");
      } else {
        assert.match(app.host.textContent, outcome === "claimed" ? /This gift was already received/ : /Gift returned to your wallet/);
        assert.equal(gift.status, "claimed");
        assert.equal(app.button("Take back"), undefined);
      }
    } finally { await app.close(); }
  });
}

test("real App: Gift QR opens with Copy and Share after funding returns the link", async () => {
  const shared = [];
  const app = await harness({ initiallyActive: "wallet-a", share: async ({ url }) => shared.push(url) });
  const secret = "d".repeat(32);
  let complete;
  app.wallet.giveGift = (_amount, keep) => {
    keep(secret);
    return new Promise((resolve) => { complete = () => resolve(secret); });
  };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.amountKey("5"); await app.click("Gift");
    assert.equal(complete, undefined);
    await app.click("Slide to fund gift");
    assert.equal(app.button("Copy link"), undefined);
    assert.equal(app.button("Share"), undefined);
    await app.settle(complete);
    assert.match(app.host.textContent, /Gift of ₿ 5/);
    await app.click("Copy link");
    await app.click("Share");
    assert.match(app.copied.at(-1), /#gift=/);
    assert.deepEqual(shared, [app.copied.at(-1)]);
    let claimed;
    app.wallet.claimGift = async value => { claimed = value; return { alreadyReceived: false }; };
    await app.click("Take back"); await app.click("Cancel");
    assert.equal(claimed, undefined);
    await app.click("Take back"); await app.click("Confirm take back");
    assert.equal(claimed, secret);
    assert.match(app.host.textContent, /Gift returned to your wallet/);
  } finally { await app.close(); }
});

// A gift is saved before it is paid; whether it then was is the wallet's to
// say, from its whole history (`giftsFunded`), read with every refresh.
const giftLink = (app) => [...app.host.querySelectorAll("button")].some((b) => b.getAttribute("aria-label") === "Gift link");

test("real App: a gift's row says what the wallet's history says: sending, not funded, or funded with its link", async () => {
  for (const made of [false, true]) {
    const secret = (made ? "a" : "b").repeat(32);
    const app = await harness({ initiallyActive: "wallet-a" });
    let finish;
    app.wallet.giveGift = (_amount, keep) => { keep(secret); return new Promise((resolve, reject) => { finish = () => (made ? resolve(secret) : reject(Object.assign(new Error("The gift could not be sent"), { paymentOutcome: "not-made" }))); }); };
    try {
      await app.activate("wallet-a"); await app.click("Send");
      await app.amountKey("5"); await app.click("Gift");
      await app.click("Slide to fund gift");
      await app.click("Activity");
      await app.expand("Gift");
      assert.match(app.host.textContent, /Sending the gift's payment/, "being paid here: neither funded nor refused yet");
      assert.equal(giftLink(app), false);
      if (made) app.wallet.fundedGifts = [`addr-${secret}`];
      await app.settle(() => finish());
      await app.emit();
      if (!app.button("Remove") && !giftLink(app)) await app.expand("Gift");
      if (made) {
        assert.equal(giftLink(app), true, "funded, as the wallet's history says");
        assert.doesNotMatch(app.host.textContent, /Not funded/);
      } else {
        assert.match(app.host.textContent, /Not funded/, "not funded, as the wallet's history says");
        assert.equal(giftLink(app), false);
      }
    } finally { await app.close(); }
  }
});

test("real App: a saved gift after a reload offers its link only as the wallet's history answers", async () => {
  const secret = "d".repeat(32);
  for (const [answer, shown] of [["unread", /could not be checked/], ["unpaid", /Not funded/], ["paid", /Not claimed yet/]]) {
    const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", instance: "copy-1", created: new Date().toISOString() }];
    const app = await harness({ initiallyActive: "wallet-a", givenGifts });
    if (answer === "unread") app.wallet.giftsFunded = async () => { throw new Error("The wallet could not be read"); };
    if (answer === "paid") app.wallet.fundedGifts = [`addr-${secret}`];
    try {
      await app.activate("wallet-a");
      await app.emit();
      await app.settle(() => {});
      await app.expand("Gift");
      assert.match(app.host.textContent, shown, answer);
      assert.equal(giftLink(app), answer === "paid", `${answer}: its link only once the wallet says it was paid`);
      if (answer === "unread") {
        // Nothing known of it: removing it asks first, and its record stays.
        await app.click("Remove");
        assert.equal(givenGifts.length, 1);
        assert.ok(app.button("Remove anyway"));
      }
    } finally { await app.close(); }
  }
});

test("real App: a gift another wallet paid is unknown here, not unfunded, and removing it asks first", async () => {
  const secret = "7".repeat(32);
  // Paid by wallet A in this browser; wallet B is open now, on the same
  // network, and its history holds no payment to it.
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", instance: "copy-1", created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-b", givenGifts });
  try {
    await app.activate("wallet-b");
    await app.emit();
    await app.settle(() => {});
    await app.expand("Gift");
    assert.doesNotMatch(app.host.textContent, /Not funded/, "B's history says nothing of A's gift");
    assert.match(app.host.textContent, /Not paid from this wallet/);
    assert.equal(giftLink(app), false);
    await app.click("Remove");
    assert.equal(givenGifts.length, 1, "the first tap does not delete it");
    assert.ok(app.button("Remove anyway"));
  } finally { await app.close(); }
});

test("real App: removing a gift the wallet did not pay still asks first", async () => {
  const secret = "8".repeat(32);
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", instance: "copy-1", created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    await app.expand("Gift");
    assert.match(app.host.textContent, /Not funded/);
    await app.click("Remove");
    assert.equal(givenGifts.length, 1);
    assert.ok(app.button("Remove anyway"));
    await app.click("Remove anyway");
    assert.equal(givenGifts.length, 0);
  } finally { await app.close(); }
});

test("real App: a gift paid in one copy of the wallet is unknown in an older copy of the same seed, not unfunded", async () => {
  const secret = "6".repeat(32);
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", instance: "copy-1", created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  app.wallet.fundedGifts = [`addr-${secret}`];
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    await app.expand("Gift");
    assert.equal(giftLink(app), true, "funded in the copy that paid it");
    // An older backup of the same words is restored: its history predates
    // the payment.
    app.wallet.fundedGifts = [];
    app.replaceCopy();
    await app.emit();
    await app.settle(() => {});
    if (!app.button("Remove")) await app.expand("Gift");
    assert.doesNotMatch(app.host.textContent, /Not funded/, "this copy's history says nothing of it");
    assert.match(app.host.textContent, /Not paid from this wallet/);
  } finally { await app.close(); }
});
