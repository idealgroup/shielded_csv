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
import { FAUCET_AFTER_LINK, restoreAsked, restoreQuestion, restoreSaved } from "../client/src/tips.js";
import { createWalletDriver } from "../client/src/wallet-driver.js";
import { createScreenHistory } from "../client/src/screen-history.js";
import { activityTabLabel } from "../client/src/activity-view.js";
import { createFaucetActions, createTokenStore, windowOf } from "../client/src/get-coins.js";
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
const tipBatchCode = transformSync(readFileSync(new URL("../client/src/tip-batch.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs", jsxFactory: "h" }).code;
const withdrawUnlockCode = transformSync(readFileSync(new URL("../client/src/withdraw-unlock.jsx", import.meta.url), "utf8"), { loader: "jsx", format: "cjs", jsxFactory: "h", jsxFragment: "React.Fragment" }).code;
const faucetHookCode = transformSync(readFileSync(new URL("../client/src/use-faucet-asks.js", import.meta.url), "utf8"), { format: "cjs" }).code;
const tick = () => new Promise(resolve => setImmediate(resolve));
const wrapper = ({ children }) => React.createElement(React.Fragment, null, children);
const element = tag => ({ children, className, ref }) => React.createElement(tag, { className, ref }, children);
const motionTags = new Map();
// A motion element keeps what a screen reader and a tap meet (its role,
// label and click), and drops the animation.
const motionElement = tag => ({ children, className, ref, role, onClick, ...props }) => React.createElement(tag, { className, ref, role, onClick, "aria-label": props["aria-label"], "aria-describedby": props["aria-describedby"], "aria-modal": props["aria-modal"] }, children);
const motion = new Proxy({}, { get: (_, tag) => {
  if (!motionTags.has(tag)) motionTags.set(tag, motionElement(tag));
  return motionTags.get(tag);
} });
const request = (id, memo, amount = 7) => ({ request: id, address: id, memo, amount, paid: 0, created: "2026-11-14T00:00:00.000Z" });
const paymentFailure = (message, outcome = "not-made") => Object.assign(new Error(message), { paymentOutcome: outcome });
const queuedWithAmount = (app, amount) => [...app.host.querySelectorAll('button[aria-label="Queued payment"]')]
  .find(button => button.closest("li")?.textContent.includes(`₿ ${amount}`));

const PAYEE_ACTION = /^(?:Change|Remove) the payment to (.*)$/;
const PAY = /^Pay (.*)$/;

// The names calls bound to `view`, refused as the adapter's are (main's
// `bound`, wallet-driver.js) unless `view` is the wallet open (`current`,
// the harness's view of it): each refusal is recorded in `names.refused`.
function boundNames(names, view, current) {
  names.refused ??= [];
  return Object.fromEntries(Object.entries(names).map(([key, call]) => [key, typeof call !== "function" ? call : async (...args) => {
    requireView(view);
    if (!sameView(view, current())) {
      names.refused.push([key, ...args]);
      throw walletChanged();
    }
    return call(...args);
  }]));
}

// The names service origin the harness's adapter is configured with.
const NAMES_ORIGIN = "https://names.test";

async function harness({ openActivity = true, share, getUserMedia, initiallyActive = null, seed = () => {}, blockReads = false, blockRemovals = false, blockCardReads = false, blockRegistryWrites = false, transact = null, faucet = null, newWallet = false, controlSendTransition = false, unlockStored = null, unusedStored = false, giftSecret = null, givenGifts = [], takeBacks = new Map(), takenBacks = new Map(), markStands = false, markGone = false, carriedGifts = [], lightning = {}, names = null, clock = null, stored: shared = null, browser = false, walletBusy = null, report = false, earlyTap = null, createWallet = null } = {}) {
  // `earlyTap`: the button tapped on the prerendered login before the app
  // took over (index.html). `createWallet`: how making a new wallet goes.
  // `report`: network.json names the server's `report`, and its `GET /report`
  // says reports are taken ("off": named, but it says they are not, or could
  // not be read). The report page stands in here; tests/report-page.test.js
  // runs the real one.
  const reportModule = {
    REPORT: "https://wallet.test/report",
    useReportStatus: () => ({ enabled: report !== "off", contact: true }),
    ReportPage: ({ screen, onDone }) => React.createElement("section", { "aria-label": "Report page", "data-screen": screen }, React.createElement("button", { onClick: onDone }, "Done")),
    ReportScreen: ({ screen, onClose }) => React.createElement("section", { "aria-label": "Report an issue full screen", "data-screen": screen },
      React.createElement("button", { "aria-label": "Close report an issue", "data-esc-close": "", onClick: onClose })),
  };
  const faucetOffers = { providers: faucet ? faucet.providers ?? ["github"] : [], welcome: Boolean(faucet), amounts: faucet ? { welcome: 5, claim: 100 } : {}, status: faucet?.status ?? null };
  // A `stored` map shared with an earlier harness is the same browser
  // reopened, or another tab of it.
  const stored = shared ?? new Map();
  const sessionValues = new Map();
  const tabSession = { getItem: key => sessionValues.get(key) ?? null, setItem: (key, value) => sessionValues.set(key, value), removeItem: key => sessionValues.delete(key) };
  const faucetSubmissions = [], faucetRequests = [], faucetNavigations = [], faucetPages = [];
  let showOffers = () => {};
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
  let queueWritesBlocked = false;
  let owedWritesBlocked = false;
  let restoreWritesBlocked = false;
  let xContactWritesBlocked = false;
  const storage = {
    getItem(key) {
      if (readsBlocked || (cardReadsBlocked && key.includes("glass_payees"))) throw new DOMException("Storage read blocked", "SecurityError");
      return stored.get(key) ?? null;
    },
    setItem(key, value) {
      if ((registryWritesBlocked && key.startsWith("glass_wallet_metadata:v1:registry:")) || (queueWritesBlocked && key.includes("glass_queued")) || (owedWritesBlocked && key.includes("glass_x_owed")) || (restoreWritesBlocked && key.includes("glass_x_restore")) || (xContactWritesBlocked && key.includes("glass_x_contacts"))) {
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
  const book = { contacts: [], introductions: [], paidIntroduced: [], requested: [], sent: [], received: [] };
  // The requests an introduction carried that the wallet paid, kept as
  // paid as it is accepted or dismissed (`paid_introduced_requests`).
  const keepPaid = (address, intro) => {
    book.paidIntroduced = [...book.paidIntroduced, ...intro.requests.filter(r => r.paid).map(r => ({ card: address, hash: r.hash, mailbox: r.mailbox, amount: r.amount, memo: r.memo, timestamp: r.timestamp, paid_at: r.timestamp, payments: r.payments ?? [] }))];
  };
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
    // Whether a call has waited a while for the lock another tab holds.
    ...(walletBusy ? { walletBusy } : {}),
    metadata, cleanupMetadata: async () => { metadata.activate(metadata.identity); return metadata.cleanup(); }, DEMO_STARTING_BALANCE: 5, FAUCET: faucet ? "/faucet" : null,
    hasStoredWallet: () => storedWallet, hasTakenWallet: () => storedWallet && !unusedStored, stillUnused: async () => !markGone, settleUnusedHint: async () => markStands, unlockStored: unlockStored ?? (() => { if (unusedStored) assert.fail("a wallet still marked unused is not opened by the page"); return opening; }),
    storedIsOtherNetwork: () => false, storedIsUnreadable: () => false,
    createWallet: createWallet ?? (async () => { await opening; return true; }),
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
    // A names service (tips to X handles) only where a test gives one. Its
    // calls bound to a wallet (`as`, a view) are refused, as the adapter's
    // are, unless that view is the wallet open (`currentView`): each refusal
    // is recorded in `names.refused`.
    // Its origin, `NAMES_ORIGIN` unless a test gives another, is what a
    // sign-in's code must have been issued by.
    ...(names ? { names: { available: true, origin: NAMES_ORIGIN, ...names, as: view => boundNames(names, view, () => currentView()) } } : {}),
    getBalance: async () => { metadata.activate(metadata.identity); return { available: 5 }; },
    getHistory: async () => ({ transfers: [], requested: book.requested, sentRequests: book.sent, receivedRequests: book.received, contacts: book.contacts, introductions: book.introductions, paidIntroduced: book.paidIntroduced, publicationFailure: null }),
    backupError: () => null,
    // Writes the browser's data into the wallet's app data.
    syncAppData: async () => {},
    // A finalised payment's sealed handoff, prepared for its row's Proof.
    prepareHandoff: async (id, { handOver = false } = {}) => ({ id, handOver, text: "sealed" }),
    storedMnemonic: async () => "alpha beta gamma",
    backupWords: async () => "alpha beta gamma",
    // How each request of this wallet's own stands, as its history says:
    // open, unless a test says otherwise (`requestStatusOf`).
    requestStatusOf: () => ({ received: 0, payments: [], pending: 0, status: "open" }),
    requestStatus: async (requests) => Object.fromEntries(requests.map(r => [r, wallet.requestStatusOf(r)])),
    // Which of these gift addresses the wallet's whole history paid
    // (`fundedGifts`, set by a test), and which of those payments it still
    // holds unsent (`unsentGifts`): none unless a test says so.
    fundedGifts: [],
    unsentGifts: [],
    giftsFunded: async (addresses) => ({
      paid: addresses.filter((address) => wallet.fundedGifts.includes(address)),
      unsent: addresses.filter((address) => wallet.unsentGifts.includes(address)),
    }),
    pay: async () => {}, payMany: async () => {}, deliverPending: async () => {},
    subscribeEvents(listener) { subscriptions.add(listener); return () => subscriptions.delete(listener); },
    courier: () => ({ current: "https://courier.test", standard: "https://courier.test", known: [] }),
    checkCourier: async () => {},
    nameCourier: async request => request,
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
      remove: async id => {
        contactCalls.push({ name: "remove", args: [id] });
        book.contacts = book.contacts.filter(c => c.id !== id);
        book.sent = book.sent.filter(r => r.contact !== id);
        book.requested = book.requested.filter(r => r.from !== id);
        book.received = book.received.map(r => r.contact !== id ? r : { ...r, contact_name: null, state: r.state === "open" ? "dismissed" : r.state });
      },
      acceptIntroduction: async (address, name) => {
        contactCalls.push({ name: "acceptIntroduction", args: [address, name] });
        const intro = book.introductions.find(i => i.mailbox === address);
        book.introductions = book.introductions.filter(i => i !== intro);
        const id = book.contacts.length + 1;
        book.contacts = [...book.contacts, { id, name, card: intro.card, pending: false, courier: null, card_courier: "https://courier.test", applied_at: 0, sent_at: 0, requests: [] }];
        // As the wallet does: a request it paid is kept as paid
        // (`paid_introduced_requests`), the others become the contact's.
        keepPaid(address, intro);
        book.received = [...book.received, ...intro.requests.filter(r => !r.paid).map(r => ({ id: `${r.hash}-${id}`, contact: id, contact_name: name, request: r.request, hash: r.hash, mailbox: r.mailbox, amount: r.amount, memo: r.memo, received: r.timestamp, state: "open", changed_at: r.timestamp }))];
        return id;
      },
      // As the wallet checks it: exactly the requests named, or none at all.
      dismissIntroduction: async (address, hashes) => {
        contactCalls.push({ name: "dismissIntroduction", args: [address, hashes] });
        const intro = book.introductions.find(i => i.mailbox === address);
        const carried = intro?.requests.map(r => r.hash) ?? [];
        if (!intro || carried.length !== hashes.length || !carried.every(h => hashes.includes(h))) return false;
        book.introductions = book.introductions.filter(i => i !== intro);
        keepPaid(address, intro);
        return true;
      },
      // As the wallet checks it: exactly the requests named, each settled;
      // each is kept as paid (`paid_introduced_requests`).
      dismissSettledIntroduction: async (address, hashes) => {
        contactCalls.push({ name: "dismissSettledIntroduction", args: [address, hashes] });
        const intro = book.introductions.find(i => i.mailbox === address);
        const carried = intro?.requests.map(r => r.hash) ?? [];
        if (!intro || carried.length !== hashes.length || !carried.every(h => hashes.includes(h)) || !intro.requests.every(r => r.settled)) return false;
        book.introductions = book.introductions.filter(i => i !== intro);
        book.paidIntroduced = [...book.paidIntroduced, ...intro.requests.map(r => ({ card: address, hash: r.hash, mailbox: r.mailbox, amount: r.amount, memo: r.memo, timestamp: r.timestamp, paid_at: r.timestamp, payments: r.payments ?? [] }))];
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
  const contactBook = boundTo(() => wallet.contactBook, new Set(["publicCard", "rotatePublicCard", "add", "rename", "remove", "acceptIntroduction", "dismissIntroduction", "dismissSettledIntroduction", "sendRequest", "cancelRequest", "dismissRequest", "shareCard", "setShareCard", "newCard", "setCourier"]), {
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
    get: (_, name) => name in paying ? paying[name]
      // A prepared handoff carries the view it was prepared under, as the
      // adapter's does.
      : name === "prepareHandoff" ? async (view, ...args) => ({ ...(await bind(() => wallet, name)(view, ...args)), view })
      : BOUND.has(name) ? bind(() => wallet, name)
      : name === "contactBook" ? contactBook : name === "withdrawals" ? withdrawals : name === "faucetTokens" ? faucetTokens
      : name === "getHistory" || name === "getBalance" ? listing(() => wallet, name)
      : wallet[name],
    has: (_, name) => name in wallet,
    ownKeys: () => [...new Set([...Reflect.ownKeys(wallet), ...BOUND])],
    getOwnPropertyDescriptor: (_, name) => ({ configurable: true, enumerable: true, writable: true, value: undefined }),
  });
  const tabs = ["Home", "Activity", "Contacts", "Settings", "Request", "Send"].map(label => ({ label, value: label.toLowerCase() }));
  // `browser`: the wallet's screens are kept in the window's history
  // (screen-history.js), whose back does what Escape does in the app: it
  // presses the innermost ×. Without it they are kept nowhere, as without
  // a History API.
  const screens = createScreenHistory(browser ? window : null, {
    back: () => [...host.querySelectorAll("button[data-esc-close]:not(:disabled)")].filter((button) => !button.closest("[inert]")).at(-1)?.click(),
  });
  const logins = [];
  const context = {
    module: { exports: {} }, h: React.createElement, React, ...(earlyTap ? { __earlyTap: earlyTap } : {}),
    window, document, crypto: webcrypto, btoa: window.btoa.bind(window), location: window.location, history: window.history,
    navigator: { share, mediaDevices: { getUserMedia }, userAgent: "Test", storage: { persist: async () => false }, ...(faucet ? { locks } : {}) }, localStorage: storage,
    sessionStorage: tabSession, AbortController,
    matchMedia: () => ({ matches: false }), URL, URLSearchParams, setTimeout: appSetTimeout, clearTimeout: appClearTimeout, setInterval, clearInterval,
    requestAnimationFrame: callback => setTimeout(callback, 0), cancelAnimationFrame: clearTimeout,
    addEventListener: window.addEventListener.bind(window), removeEventListener: window.removeEventListener.bind(window),
    fetch: async () => ({ json: async () => ({ USD: 100 }) }),
    ResizeObserver: class {
      constructor(report) { this.report = report; }
      observe(target) {
        if (target.matches('[aria-label="Onboard and recent recipients"]')) {
          this.report([{ target, contentRect: { width: 330 } }]);
        }
      }
      disconnect() {}
    },
    // The app's clock, moved on by a test that gives one.
    ...(clock ? { Date: class extends Date { static now() { return clock(); } } } : {}),
    require(name) {
      if (name === "react") return React;
      if (name === "./use-keypad-keyboard.js") return require("../client/src/use-keypad-keyboard.js");
      if (name === "react-dom") return require("react-dom");
      if (name === "react-dom/client") return { createRoot: () => ({ render() {} }) };
      if (name === "./contact-book.js") return require("../client/src/contact-book.js");
      if (name === "./wallet-view.js") return require("../client/src/wallet-view.js");
      if (name === "./payment-intent.js") return require("../client/src/payment-intent.js");
      if (name === "./contact-requests.js") return require("../client/src/contact-requests.js");
      if (name === "./activity-view.js") return require("../client/src/activity-view.js");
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
        // `takeBacks`: the take-backs started in this browser, by record id,
        // as a reload finds them.
        markTakingBack: (id, by) => takeBacks.set(id, { identity: by.identity, instance: by.instance ?? null }),
        takingBack: (id) => takeBacks.get(id) ?? null,
        settleTakingBack: (id) => takeBacks.delete(id),
        // `takenBacks`: the gifts taken back here, by record id, and the coin each returned.
        markTakenBack: (id, coin) => takenBacks.set(id, coin ?? null),
        takenBack: (id) => (takenBacks.has(id) ? { coin: takenBacks.get(id) } : null),
        returnedCoins: () => new Set([...takenBacks.values()].filter(Boolean)),
      }) };
      if (name.includes("captcha")) return {
        GATED: true, CAPTCHA: faucet ? "/create" : null, askCreate: async () => null,
        welcome: async request => { faucetSubmissions.push(request); return faucet?.submit?.(request) ?? "new"; },
        retryWelcome: async request => { faucetSubmissions.push(request); return faucet?.submit?.(request) ?? "new"; },
      };
      // Each login shown is recorded (`logins`) with the tap it was handed;
      // one handed Create (`createNow`) makes the wallet as it mounts, as the
      // real login does.
      if (name === "./login.jsx" && (newWallet || unusedStored || markStands)) return { Login: ({ onCreate, onReport, error, createNow, restoring }) => {
        React.useEffect(() => {
          logins.push({ createNow, restoring });
          if (createNow) onCreate().catch(() => {});
        }, []);
        return React.createElement(React.Fragment, null,
          React.createElement("button", { onClick: () => onCreate() }, "Create new wallet"),
          error && React.createElement("p", { role: "alert" }, error),
          onReport && React.createElement("button", { onClick: () => onReport("login") }, "Report an issue"));
      } };
      if (name === "./report.jsx") return report ? reportModule : {};
      if (name === "./faucet.jsx") return {
        // One object, as the real hook's state is: the faucet hook's
        // effects follow its status and providers.
        // A status read later (`app.faucetStatus`) replaces it, as a check
        // of the real hook's does.
        useFaucetOffers: () => { const [offers, setOffers] = React.useState(faucetOffers); showOffers = setOffers; return offers; },
        FaucetPane: () => null, useFaucetStalled() {},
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
        // A button by default, as the real control is: inside a form it
        // submits only where it says so.
        PressDepth: ({ children, onClick, disabled, className, ...props }) => React.createElement("button", { type: props.type ?? "button", onClick, disabled, className, "aria-label": props["aria-label"], "aria-current": props["aria-current"], "aria-pressed": props["aria-pressed"] }, children),
        usePressDepth: () => ({ pressed: false, origin: null, bind: {}, ref() {} }), PRESS: {},
      };
      if (name.includes("floating-label")) return { FloatingLabelInput: ({ label, value, onChange, inputRef, trailing, readOnly, hint }) => React.createElement("label", null,
        React.createElement("input", { "aria-label": label, value, ref: inputRef, readOnly, onChange: event => onChange?.(event.target.value) }), trailing, hint && React.createElement("span", null, hint)) };
      if (name.includes("copy-button")) return { useCopyToClipboard: () => ({ copy(text) { copied.push(text); }, status: "" }) };
      if (name.endsWith("/modal")) return { Modal: ({ open, children, title, closeLabel, onClose, showClose = true }) => !open ? null : closeLabel !== undefined
        ? React.createElement("section", { role: "dialog", "aria-label": title }, React.createElement("button", { "aria-label": closeLabel, onClick: onClose }), children)
        : React.createElement("section", null, children, showClose && onClose && title && React.createElement("button", { onClick: onClose }, `Close ${title}`)) };
      if (name.includes("popover")) return { Popover: ({ open, onOpenChange, trigger, children }) => React.createElement(React.Fragment, null,
        trigger && React.cloneElement(trigger, { onClick: () => onOpenChange(!open) }), open ? React.createElement("section", null, children) : null) };
      if (name.includes("collapsible-banner")) return { CollapsibleBanner: ({ title, description, action, onDismiss, dismissLabel, dismissible = true }) => React.createElement("section", { role: "alert" }, title, description, action,
        dismissible && onDismiss && React.createElement("button", { onClick: onDismiss }, dismissLabel ?? "Dismiss notice")) };
      // Radios named by their options, with no text of their own, so a
      // row's text is all a test reads from the list.
      // Activity's tabs the same way, each named as the real tabs name it
      // (`activityTabLabel`), Pending's dot as `data-dot`.
      if (name === "./activity-tabs.jsx") return { ActivityTabs: ({ label, options, value, onChange, waiting = 0 }) =>
        React.createElement("div", { role: "radiogroup", "aria-label": label }, options.map(option =>
          React.createElement("input", { key: option.value, type: "radio", "aria-label": activityTabLabel(option, waiting), "data-dot": option.value === "pending" && waiting > 0 ? "" : undefined, checked: value === option.value, onChange: () => onChange(option.value) }))) };
      if (name.includes("segmented-control")) return { SegmentedControl: ({ label, options, value, onValueChange }) =>
        React.createElement("div", { role: "radiogroup", "aria-label": label }, options.map(option =>
          React.createElement("input", { key: option.value, type: "radio", "aria-label": option.label, checked: value === option.value, onChange: () => onValueChange(option.value) }))) };
      if (name.includes("slide-to-confirm")) return { SlideToConfirm: ({ onConfirm, label, confirmedLabel, disabled }) => {
        const [confirmed, setConfirmed] = React.useState(false);
        return React.createElement("button", {
          type: "button",
          "aria-label": label,
          "aria-disabled": disabled || confirmed || undefined,
          "data-confirmed-label": confirmed ? confirmedLabel : undefined,
          onClick: () => { if (onConfirm() !== false) setConfirmed(true); },
        }, confirmed ? confirmedLabel : label);
      } };
      if (name === "./motion.jsx") return { FADE: { exit: {} }, Fade: element("div"), Swap: element("span"), Collapse: wrapper };
      if (name === "./shell.jsx") return {
        ...shellActions(React), TABS: tabs, formatBtc: amount => `₿ ${amount}`, useFit: () => () => {},
        WalletFrame: ({ title, top, close, foot, notice, children, onSelect, badges = {} }) => React.createElement("main", null,
          title && React.createElement("h1", null, title), top,
          close && React.createElement("button", { "aria-label": close.label, onClick: close.onClick, "data-esc-close": "" }), children, foot, notice,
          // A tab's badge as its count, read by `badge`; the button's text stays its label.
          React.createElement("nav", null, tabs.map(tab => React.createElement("button", { key: tab.value, onClick: () => onSelect(tab.value), "data-badge": badges[tab.value] > 0 ? String(badges[tab.value]) : undefined }, tab.label)))),
        WalletHome: ({ balance, activity, banner, children, onSend, onReceive, onGetCoins, onActivity }) => React.createElement("section", null,
          React.createElement("p", { "data-balance": "" }, `Balance ${balance}`),
          React.createElement("button", { onClick: onSend }, "Send"),
          React.createElement("button", { onClick: onReceive }, "Request"),
          onGetCoins && React.createElement("button", { onClick: onGetCoins }, "Get coins"),
          React.createElement("button", { onClick: onActivity }, "View activity"),
          banner, activity ?? "No activity yet", children),
        ActivityLayout: ({ filter, message, history, foot }) => React.createElement("section", null, filter, message, history, foot),
        Balance: ({ balance, text }) => React.createElement("p", { "data-balance": "" }, text ?? `Balance ${balance}`),
        NoTransactions: () => React.createElement("p", null, "No transactions yet"),
        EmptyState: ({ children, action }) => React.createElement("p", null, children, action),
        HISTORY_ICON: "", ExplorerLink: () => null, EXPLORE_ICON: "",
        BackupWordsButton: ({ onClick }) => React.createElement("button", { onClick }, "Hold for backup"),
      };
      if (name === "./mnemonic-input.jsx") return { MnemonicInput: ({ words }) => React.createElement("ol", null, words.map((word, i) => React.createElement("li", { key: i }, word))) };
      if (name === "./withdraw.js") return require("../client/src/withdraw.js");
      if (name === "./withdraw-sign-in.js") return require("../client/src/withdraw-sign-in.js");
      if (name === "./lightning.js") return require("../client/src/lightning.js");
      if (name === "./tip-batch.jsx") {
        const batchContext = { ...context, module: { exports: {} } };
        vm.runInNewContext(tipBatchCode, batchContext);
        return batchContext.module.exports;
      }
      if (name === "./withdraw-unlock.jsx") {
        const unlockContext = { ...context, module: { exports: {} } };
        vm.runInNewContext(withdrawUnlockCode, unlockContext);
        return unlockContext.module.exports;
      }
      if (name === "./tip-batch.js") return require("../client/src/tip-batch.js");
      if (name === "./tips.js") return require("../client/src/tips.js");
      if (name === "./time-ago.js") return require("../client/src/time-ago.js");
      if (name === "./theme.js") return { readTheme: () => "system", saveTheme: () => {}, watchSystemTheme: () => () => {} };
      if (name === "./request-history.js") return require("../client/src/request-history.js");
      if (name === "./reveal.js") return require("../client/src/reveal.js");
      if (name === "./faucet-history.js") return require("../client/src/faucet-history.js");
      if (name === "./faucet-asks.js") return require("../client/src/faucet-asks.js");
      if (name === "./faucet-attempts.js") return faucetAttempts;
      if (name === "./faucet-tab.js") return faucetTab;
      if (name === "./get-coins.js") return { createFaucetActions, createTokenStore, windowOf, inspectFaucetPayment: async request => {
        if (!faucet?.inspect) throw new Error("Faucet status unavailable");
        return faucet.inspect(request);
      }, readFaucetStatus: async request => {
        if (!faucet?.status) throw new Error("Faucet status unavailable");
        return faucet.status(request);
      } };
      if (name === "./use-request-payments.js") return require("../client/src/use-request-payments.js");
      if (name === "./wallet-metadata.js") return require("../client/src/wallet-metadata.js");
      if (name === "./screen-history.js") return { useBackSteps: screens.useBackSteps };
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
    host, metadata, stored, wallet, book, logins, commits: () => commits, contactCalls, issued: () => issued, copied, handedOut, boundCalls,
    // Another copy of the same wallet takes this one's place (another tab
    // restored its words or imported its file): the identity stays, every
    // view read before names a wallet no longer open.
    replaceCopy() { copy++; },
    // The view of the wallet open now, as a turn would mint it.
    view: () => currentView(),
    view: () => currentView(),
    faucetSubmissions, faucetRequests, faucetNavigations, faucetPages,
    // The faucet page's bridge: where a sign-in it is handed would open.
    faucetNavigate: url => { faucetNavigations.push(url); }, faucetPage: () => faucetPage, session: tabSession, faucetState: () => faucetHook,
    // The faucet's status, read once the page is up.
    async faucetStatus(status) { await act(async () => { showOffers(offers => ({ ...offers, status })); await tick(); }); },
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
    // Whether the history row that shows `text` opens: a row with nothing
    // to do is no button at all, so it has no `aria-expanded`.
    expandable(text) { return [...host.querySelectorAll("button[aria-expanded]")].some(button => button.textContent.includes(text)); },
    tappable(text) { return [...host.querySelectorAll("li > div > button")].some(button => button.textContent.includes(text)); },
    amountKey(key) { return typeAmount(host, key); },
    async click(label) {
      if (typeof label === "string" && PAYEE_ACTION.test(label) && this.button(label)?.getAttribute("aria-label") !== label) await this.click(`Payment to ${label.match(PAYEE_ACTION)[1]}`);
      if (typeof label === "string" && PAY.test(label) && this.button(label)?.hasAttribute("aria-expanded")) await this.click(this.button(label));
      // My contact closes with Escape, or a tap outside its code.
      if (label === "Close my contact") { await act(async () => { window.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Escape" })); await tick(); }); return; }
      const button = typeof label === "string" ? this.button(label) : label; assert.ok(button, `button ${label}`); await act(async () => { button.click(); await tick(); });
    },
    async activate(identity) { await act(async () => { metadata.activate(identity); finishOpen(); await tick(); }); },
    async fill(label, value) {
      const input = host.querySelector(`input[aria-label="${label}"], textarea[aria-label="${label}"]`); assert.ok(input, `input ${label}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(input.tagName === "TEXTAREA" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype, "value").set.call(input, value);
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // Send opens on Send to: Gift is its Onboard someone new, Scan its
    // field's icon.
    async chooseSendOption(label) {
      if (label === "Contact") return;
      await this.click(label === "Gift" ? "Onboard someone new" : label);
    },
    // Enter payment request, on the scanner's foot; a withdrawal goes on
    // past the page before its review.
    async payTo(value) {
      if (!this.button("Enter payment request")) await this.click("Scan");
      await this.click("Enter payment request");
      await this.fill(wallet.withdrawals.available ? "Request or address" : "Payment request", value);
      await this.click("Done");
      if (this.button("Continue")) await this.click("Continue");
    },
    // Payees listed on Send to multiple recipients' Addresses tab, then the
    // review, the first of them on the pad.
    async payMany(...values) {
      await this.click("Send to multiple recipients");
      const radio = host.querySelector('[role="radiogroup"][aria-label="Recipient kind"] input[aria-label="Addresses"]'); assert.ok(radio, "the Addresses tab");
      await act(async () => { radio.click(); await tick(); });
      const input = host.querySelector('input[aria-label="Addresses or payment requests"]'); assert.ok(input, "the Addresses tab's box");
      const event = new window.Event("paste", { bubbles: true, cancelable: true });
      event.clipboardData = { getData: () => values.join("\n") };
      await act(async () => { input.dispatchEvent(event); await tick(); });
      await this.click(`Continue with ${values.length}`);
    },
    // The amount of payee `i` on the review of a list, typed into its box.
    async amountFor(i, value) {
      const input = [...host.querySelectorAll('input[aria-label^="Amount for "]')][i]; assert.ok(input, `payee ${i}`);
      await act(async () => {
        Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value").set.call(input, String(value));
        input.dispatchEvent(new window.Event("input", { bubbles: true }));
        await tick();
      });
    },
    // A payee's amount on a review (its box, or the figure the pad types):
    // whether the payment to `name` is listed.
    listed(name) { return host.querySelector(`[aria-label="Amount for ${name}"]`); },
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
    recover() { readsBlocked = false; removalsBlocked = false; cardReadsBlocked = false; registryWritesBlocked = false; queueWritesBlocked = false; owedWritesBlocked = false; restoreWritesBlocked = false; xContactWritesBlocked = false; },
    blockQueueWrites() { queueWritesBlocked = true; },
    blockRegistryWrites() { registryWritesBlocked = true; },
    blockOwedWrites() { owedWritesBlocked = true; },
    blockXContactWrites() { xContactWritesBlocked = true; },
    blockRestoreWrites() { restoreWritesBlocked = true; },
    block() { readsBlocked = true; removalsBlocked = true; },
    async settle(fn) { await act(async () => { fn(); await tick(); }); },
    // The browser's history: where it stands and how many steps the
    // screens show, its own back and forward, each once the two agree again.
    screens: () => screens.status(),
    async browserBack() { await this.travel(() => window.history.back()); },
    async browserForward() { await this.travel(() => window.history.forward()); },
    // The browser's own move, once it has landed and the screens agree,
    // waited for a few milliseconds at a time, each in React's act so what
    // the screens do meanwhile is rendered.
    // With no move, it waits for the history to follow the screens.
    async travel(move) {
      let landed = !move;
      if (move) window.addEventListener("popstate", () => { landed = true; }, { once: true });
      await act(async () => { move?.(); });
      for (let i = 0; i < 100; i++) {
        await act(async () => { await new Promise((resolve) => setTimeout(resolve, 2)); });
        const now = screens.status();
        if (landed && !now.moving && !now.stepping && now.depth === now.steps) break;
      }
    },
    async close() { finishOpen(); await act(async () => { root.unmount(); await tick(); }); host.remove(); screens.dispose(); },
  };
  if (openActivity && app.button("Activity")) await app.click("Activity");
  return app;
}

test("real App: Home opens with the balance, Send, Request and an Activity preview", async () => {
  const app = await harness({ openActivity: false });
  try {
    assert.ok(app.host.querySelector("[data-balance]"));
    assert.match(app.host.textContent, /No activity yet/);
    assert.ok(app.button("Request"));
    assert.ok(app.button("Send"));
    assert.equal(app.button("Get coins"), undefined, "the faucet link only appears on supported networks");
    await app.click("View activity");
    assert.match(app.host.textContent, /No transactions yet/);
    await app.click("Contacts");
    assert.ok(app.button("Share my contact"));
  } finally { await app.close(); }
});

test("real App: a wallet busy in another tab is said above the tab bar, covering no control, until this tab has it", async () => {
  const listeners = new Set();
  let busy = false;
  const walletBusy = { now: () => busy, subscribe: (listener) => { listeners.add(listener); return () => listeners.delete(listener); } };
  const app = await harness({ openActivity: false, walletBusy });
  const tell = (now) => act(async () => { busy = now; for (const listener of listeners) listener(now); await tick(); });
  const said = /The wallet is busy in another tab\. Switch to that tab or close it to continue\./;
  try {
    assert.doesNotMatch(app.host.textContent, said);
    // In the wallet's frame, just above the tab bar, in the flow: over no
    // title, ×, slide or tab.
    const placed = () => {
      const notice = [...app.host.querySelectorAll('[role="status"]')].find((el) => said.test(el.textContent));
      assert.ok(notice, "the notice shows");
      const nav = app.host.querySelector("main > nav");
      assert.equal(notice.closest("main > *")?.nextElementSibling, nav, "just above the tab bar");
      for (let el = notice; el && el !== app.host; el = el.parentElement) assert.doesNotMatch(el.className ?? "", /\b(fixed|absolute)\b/);
    };
    await tell(true);
    assert.match(app.host.textContent, said);
    placed();
    await app.click("Send");
    assert.match(app.host.textContent, said, "on every screen");
    placed();
    assert.ok(app.host.querySelector("main > [data-esc-close]"), "Send's × is still there");
    await tell(false);
    assert.doesNotMatch(app.host.textContent, said);
  } finally { await app.close(); }
});

test("real App: Send opens on Send to, and a withdrawal shows the page before its review", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: payoutRails });
  let payments = 0;
  app.wallet.pay = app.wallet.payMany = async () => { payments++; };
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    assert.equal(app.host.querySelector("h1").textContent, "Send");
    assert.ok(app.host.querySelector('input[aria-label="Contact, X @handle or address"]'));
    assert.ok(app.button("Scan"));
    assert.ok(app.button("Onboard someone new"));
    assert.equal(app.host.querySelector('[aria-label="Number pad"]'), null);
    for (const label of ["Slide to continue", "Contact", "Withdraw", "Enter payment request", "Slide to send", "Send settings"]) {
      assert.equal(app.button(label), undefined, label);
    }
    await enterSendTo(app, "lntbs1amountless");
    assert.match(app.host.textContent, /You’re leaving the private pool/);
    assert.match(app.host.textContent, /payout service can see the amount and destination/i);
    assert.match(app.host.textContent, /Routing fee shown before you pay/);
    assert.equal(app.host.querySelector('[aria-label="Number pad"]'), null);
    await app.click("Close Send");
    assert.ok(app.button("Onboard someone new"), "Back from the page returns to Send to");
    await enterSendTo(app, "lntbs1amountless");
    await app.click("Continue");
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'), "the review");
    await app.amountKey("3");
    assert.equal(app.host.querySelector('output[data-current-amount]')?.textContent, "3");
    assert.ok(app.button("Slide to withdraw"));
    assert.equal(payments, 0);
    assert.ok(!app.button("Cancel the payment") && !app.button("Cancel"), "the frame's × is the way back");
    await app.click("Close Send");
    assert.ok(app.button("Onboard someone new"), "the frame's × on the review returns to Send to");
    assert.equal(payments, 0);
  } finally { await app.close(); }
});

test("real App: a tip link opens its tip review in the case the link writes", async () => {
  window.history.replaceState(null, "", "/#tip=@MixedExample");
  const looked = [];
  const names = {
    resolve: async handle => { looked.push(handle); return { registered: false, handle, address: null }; },
    // The account's preview answers in lowercase: it says nothing of the case.
    profile: async handle => ({ state: "found", handle, name: "Mixed", picture: null }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names, openActivity: false });
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.equal(app.host.querySelector('input[aria-label="X handle"]')?.value, "MixedExample");
    assert.match(app.host.textContent, /Mixed/, "the preview has answered");
    assert.deepEqual([...new Set(looked)], ["mixedexample"], "looked up lowercased");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: a starter X handle picked on Send to opens its tip review in the case the list shows", async () => {
  const names = {
    resolve: async handle => ({ registered: false, handle, address: null }),
    // The account's preview answers in lowercase: it says nothing of the
    // case, so the starter's stays.
    profile: async handle => ({ state: "found", handle, name: "Liam", picture: null }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Tip @liameagen on X");
    await app.settle(() => {});
    assert.equal(app.host.querySelector('input[aria-label="X handle"]')?.value, "liameagen");
    assert.match(app.host.textContent, /Liam/, "the preview has answered");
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

test("real App: Request opened again starts blank, on the any-amount request it holds", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    await app.click("Add amount"); await app.amountKey("5"); await app.click("Done");
    await app.click("Choose a contact to ask"); await app.click("Alice");
    assert.match(app.card().getAttribute("aria-label"), /₿ 5, from Alice$/);
    const made = JSON.parse(app.metadata.getItem("glass_requests")).length;
    for (const leave of [() => app.click("Close Request"), () => app.click("Activity")]) {
      await leave();
      await app.click("Request");
      assert.equal(app.host.querySelector('output[aria-label="Amount"]').textContent, "any amount", "the amount starts blank");
      assert.equal(app.host.querySelector('output[aria-label="From"]').textContent, "anyone", "and the contact");
      assert.match(app.card().getAttribute("aria-label"), /^Requested amount, any amount$/);
      assert.equal(JSON.parse(app.metadata.getItem("glass_requests")).length, made, "no request is made for opening it");
    }
  } finally { await app.close(); }
});

// The Lightning payout service and the bridge, as Send reads them.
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
// Types `value` into Send to's field and presses Enter.
async function enterSendTo(app, value) {
  await app.fill("Contact, X @handle or address", value);
  const field = app.host.querySelector('input[aria-label="Contact, X @handle or address"]');
  await act(async () => { field.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true })); await tick(); });
}

test("real App: a Bitcoin address on Send to shows the Bitcoin wording before its review", async () => {
  const app = await harness({ initiallyActive: "wallet-a", lightning: payoutRails });
  try {
    Object.assign(app.wallet.withdrawals, bridgeRail);
    await app.activate("wallet-a");
    await app.click("Send");
    await enterSendTo(app, "bitcoin-destination");
    assert.match(app.host.textContent, /You’re leaving the private pool/);
    assert.match(app.host.textContent, /payout amount and destination publicly visible on-chain/i);
    assert.match(app.host.textContent, /Network fee taken from the amount/);
    assert.ok(!app.button("Cancel"), "the frame's × is the way back");
    await app.click("Close Send");
    assert.ok(app.button("Onboard someone new"));
    await enterSendTo(app, "bitcoin-destination");
    await app.click("Continue");
    assert.ok(app.button("Slide to withdraw"));
    assert.doesNotMatch(app.host.textContent, /Bitcoin withdrawals make the payout amount/, "the page just passed is not repeated");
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

test("real App: Copy reuses the QR request and zero returns to any amount", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Request");
    assert.equal(app.host.querySelector("textarea"), null);
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').textContent, "any amount");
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
      // One banner at a time: data that did not load shows first, and the
      // failed clearing once it has loaded.
      assert.match(app.host.textContent, blockedReads ? /Wallet data not loaded/ : /Could not clear previous wallet data/);
      assert.equal(app.host.querySelectorAll('[role="alert"]').length <= 1, true, "never two banners");
      app.recover();
      await app.emit(); // The next SDK call retries activation under its lock.
      assert.match(app.host.textContent, /Could not clear previous wallet data/);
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
    assert.ok(app.listed("payee-befo…re-loading"), "the payment typed before loading stays listed");
    assert.match(app.host.textContent, /₿ 5/);
    await app.settle(() => {});
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.deepEqual(paid, [{ to: "payee-before-loading", amount: 5 }]);
  } finally { await app.close(); }
});

test("real App: Send opened again starts afresh on Send to, not on the payments left", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const paid = [];
  app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.payMany("alice", "bob"); await app.amountFor(0, "2");
    await app.amountFor(1, "3");
    await app.click("Activity"); await app.click("Send");
    assert.ok(app.button("Onboard someone new"), "Send to");
    assert.equal(Boolean(app.listed("alice…alice")), false);
    assert.equal(Boolean(app.listed("bob…bob")), false);
    await app.click("Close Send"); await app.click("Send");
    assert.ok(app.button("Onboard someone new"), "the × and Home's Send too");
    assert.deepEqual(paid, []);
  } finally { await app.close(); }
});

test("real App: entering a pasted list opens its review and sends once through payMany", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const paid = [];
  app.wallet.pay = async () => assert.fail("expected a batch");
  app.wallet.payMany = async batch => { paid.push(Array.from(batch, payment => ({ ...payment }))); };
  app.wallet.parseRequest = async request => ({ address: request, amount: request === "alice" ? 2 : null });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.payTo("scsv:alice\nbob");
    assert.ok(app.host.querySelector('input[aria-label^="Amount for"]'), "an amount box for the entry with none");
    assert.equal(paid.length, 0);
    await app.amountFor(0, "3");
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
    await app.click("Continue");
    await app.amountKey("2");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    // Asked of the wallet its status named (the bound call takes its view).
    assert.deepEqual(calls, [["bitcoin-destination", 2, null, true]]);
  } finally { await app.close(); }
});

// A bridge with a post gate, its post step in the real App: `made`, each
// withdrawal asked of the wallet.
const POST_GATE = { issuer: "bridge", epoch: 1 };
function gatedRail(app, made = []) {
  app.wallet.getBalance = async () => ({ available: 20 });
  Object.assign(app.wallet.withdrawals, {
    available: true, l1: "testnet", isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
    owner: async () => "wallet-a", states: async () => [], list: async () => [], used: async () => false,
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20, gate: POST_GATE, post_code: "shielded-0123" }),
    tokens: async () => ["token-1", "token-2"],
    withdraw: async (...args) => { made.push(args); },
  });
  return made;
}
const POST_LINK = "https://x.com/someone/status/123";
const POST_STEP = /Withdrawals open with one public post/;
const LEAVING = /You’re leaving the private pool/;
// The withdrawal a wallet left at the post step: one record per wallet,
// `glass_withdrawal_draft:["<owner>"]`.
const DRAFT_KEY = (owner = "wallet-a") => `glass_withdrawal_draft:${JSON.stringify([owner])}`;
const draftOf = (app, owner = "wallet-a") => (app.stored.has(DRAFT_KEY(owner)) ? JSON.parse(app.stored.get(DRAFT_KEY(owner))) : null);
const draftEntry = (draft, { owner = "wallet-a", at = Date.now() } = {}) => [DRAFT_KEY(owner), JSON.stringify({ ...draft, owner, at })];
const gatedHarness = (options = {}) => harness({ initiallyActive: "wallet-a", ...options });
// Opens window.open's tabs into `opened` while `run` runs.
async function capturingTabs(run) {
  const opened = [];
  const open = window.open;
  window.open = (...args) => { opened.push(args); return null; };
  try { return await run(opened); } finally { window.open = open; }
}
// Send to `bitcoin-destination` for `amount`, slid to the post step.
async function toPostStep(app, amount = "5") {
  await app.click("Send");
  await app.payTo("bitcoin-destination");
  await app.amountKey(amount);
  await app.click("Slide to withdraw");
  assert.match(app.host.textContent, POST_STEP);
}

test("real App: the post step says to come back, and Copy text copies the post's text and keeps the withdrawal", async () => {
  const app = await gatedHarness();
  gatedRail(app);
  try {
    await capturingTabs(async (opened) => {
      await app.activate("wallet-a"); await app.emit();
      await toPostStep(app);
      assert.match(app.host.textContent, /After posting, come back to this page and paste your post's link below/);
      assert.equal(draftOf(app), null, "nothing is kept until the user leaves for X");
      await app.click("Copy the post's text");
      assert.equal(app.copied.at(-1), "Unshielding to testnet from shielded-0123");
      assert.deepEqual([draftOf(app).to, draftOf(app).amount], ["bitcoin-destination", 5]);
      await app.click("Post on X");
      assert.equal(opened.length, 1);
      assert.equal(opened[0][1], "_blank", "a new tab: the wallet stays open behind it");
      assert.equal(new URL(opened[0][0]).searchParams.get("text"), app.copied.at(-1), "the same text Post on X writes");
    });
  } finally { await app.close(); }
});

// A gate that asks for a sign-in (`gate.signin`): the page leaves for the
// provider and comes back with a pass in the fragment, which goes to the
// bridge at once, in the tab and for the wallet that began it.
const SIGN_IN_GATE = { ...POST_GATE, tokens: 1, signin: { issuer: "https://faucet.test", post: true } };
const SIGN_IN_PASS = "ab".repeat(200);
const signInMark = (over = {}) => JSON.stringify({ view: A_VIEW, provider: "x", post: POST_LINK, payment: null, at: Date.now(), ...over });
const serviceStatus = async (url) => {
  assert.equal(url, "https://faucet.test/status");
  return { ok: true, json: async () => ({ withdrawals: { providers: ["x", "github"], wait_days: 7 } }) };
};
async function signedInForWithdrawal({ mark = signInMark(), hash = `withdraw=pass&provider=x&pass=${SIGN_IN_PASS}`, tokens = async () => ["token-1"], seed = () => {} } = {}) {
  window.history.replaceState(null, "", `/#${hash}`);
  const { fetch } = globalThis;
  globalThis.fetch = serviceStatus;
  const app = await gatedHarness({ controlSendTransition: true, seed(context) {
    if (mark) context.session.setItem("glass_withdrawal_sign_in", mark);
    context.stored.set(...draftEntry({ to: "bitcoin-destination", amount: 5 }));
    seed(context);
  } });
  const made = gatedRail(app), asked = [];
  Object.assign(app.wallet.withdrawals, {
    configured: true,
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20, gate: SIGN_IN_GATE, post_code: "shielded-0123" }),
    tokens: async (...args) => { asked.push(args); return tokens(); },
  });
  const { close } = app;
  app.close = async () => { await close(); globalThis.fetch = fetch; window.history.replaceState(null, "", "/"); };
  return { app, made, asked };
}

test("real App: a withdrawal sign-in that comes back unlocks at once and fills Send in again, unsent", async () => {
  const { app, made, asked } = await signedInForWithdrawal();
  try {
    assert.equal(window.location.hash, "", "the pass is out of the address bar once read");
    await app.activate("wallet-a"); await app.emit(); await app.emit();
    assert.deepEqual(asked.map((args) => args.slice(-3)), [[POST_LINK, undefined, SIGN_IN_PASS]], "asked once, with the post kept and the pass");
    assert.equal(made.length, 0, "nothing goes out without a slide");
    for (const store of [app.stored, app.session]) assert.ok(!JSON.stringify([...(store.entries?.() ?? [])]).includes(SIGN_IN_PASS), "the pass is stored nowhere");
    assert.equal(app.session.getItem("glass_withdrawal_sign_in"), null);
    if (app.button("Continue")) await app.click("Continue");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    assert.deepEqual(made.map((args) => args.slice(0, 3)), [["bitcoin-destination", 5, "token-1"]]);
  } finally { await app.close(); }
});

test("real App: a Bitcoin withdrawal whose token is good for Lightning only says so, and offers no sign-in", async () => {
  const { app, made } = await signedInForWithdrawal();
  app.wallet.withdrawals.used = async () => "lightning";
  try {
    await app.activate("wallet-a"); await app.emit(); await app.emit();
    if (app.button("Continue")) await app.click("Continue");
    await app.click("Slide to withdraw");
    assert.match(app.host.textContent, /This withdrawal can now be made only over Lightning/);
    assert.doesNotMatch(app.host.textContent, /This account has made its withdrawal/);
    assert.equal(app.button("Sign in with X"), undefined);
    assert.equal(made.length, 0);
  } finally { await app.close(); }
});

test("real App: the token of a Lightning payment that came back pays another Lightning payment, with no sign-in", async () => {
  const { app } = await signedInForWithdrawal({ seed: ({ stored }) => { stored.set(...draftEntry({ to: "lntbs1amountless", amount: 5 })); } });
  const paid = [];
  let state = "lightning";
  app.wallet.withdrawals.used = async () => state;
  Object.assign(app.wallet.lightning, {
    ...payoutRails, terms: async () => ({ ...(await payoutRails.terms()), view: A_VIEW, token_required: true }), quote: async () => 1,
    pay: async (...args) => { paid.push(args); state = true; return {}; },
  });
  try {
    await app.activate("wallet-a"); await app.emit(); await app.emit();
    if (app.button("Continue")) await app.click("Continue");
    await app.click("Slide to withdraw");
    await app.finishSendTransition();
    assert.deepEqual(paid.map((args) => [args[1], args.at(-1)]), [["lntbs1amountless", "token-1"]]);
  } finally { await app.close(); }
});

test("real App: a withdrawal sign-in begun for another wallet asks the bridge nothing", async () => {
  const { app, asked } = await signedInForWithdrawal({ mark: signInMark({ view: makeView("wallet-b", "copy-1", null) }) });
  try {
    await app.activate("wallet-a"); await app.emit(); await app.emit();
    assert.deepEqual(asked, []);
    assert.match(app.host.textContent, /started from another wallet, so it was not used here/);
  } finally { await app.close(); }
});

test("real App: a withdrawal sign-in that must wait says from when", async () => {
  const { app, asked } = await signedInForWithdrawal({ hash: "withdraw=wait&provider=x&at=1766600000" });
  try {
    await app.activate("wallet-a"); await app.emit(); await app.emit();
    assert.deepEqual(asked, []);
    assert.match(app.host.textContent, /You can withdraw from .*202[45]/);
  } finally { await app.close(); }
});

test("real App: a withdrawal left at the post step fills Send in after a reload, and goes on as any withdrawal", async () => {
  const app = await gatedHarness({ controlSendTransition: true });
  gatedRail(app);
  let reloaded;
  const open = window.open;
  const keptAtOpen = [];
  window.open = () => { keptAtOpen.push(draftOf(app)); return null; };
  try {
    await app.activate("wallet-a"); await app.emit();
    await toPostStep(app, "7");
    await app.click("Post on X");
    assert.deepEqual(keptAtOpen.map(d => [d?.to, d?.amount]), [["bitcoin-destination", 7]], "in storage when window.open is called");
    // The phone reloads the tab while X is open: the page ends as it is.
    reloaded = new Map(app.stored);
  } finally { window.open = open; await app.close(); }
  const again = await gatedHarness({ controlSendTransition: true, stored: reloaded });
  const made = gatedRail(again);
  try {
    await again.activate("wallet-a"); await again.emit();
    // Send, filled in, from its first step: the page before the review.
    assert.match(again.host.textContent, LEAVING);
    await again.click("Continue");
    assert.equal(again.host.querySelector("output[data-current-amount]")?.textContent, "7");
    assert.doesNotMatch(again.host.textContent, POST_STEP, "nothing skipped");
    assert.deepEqual(made, []);
    // The amount can be changed as on any review.
    await again.amountKey("Delete");
    await again.amountKey("8");
    await again.click("Slide to withdraw");
    assert.match(again.host.textContent, POST_STEP, "the slide asks for the post");
    await again.fill("Link to your post", POST_LINK);
    await again.click("Unlock withdrawals");
    await again.finishSendTransition();
    assert.deepEqual(made, [["bitcoin-destination", 8, "token-1", false]]);
    assert.equal(draftOf(again), null, "made, it is not kept");
  } finally { await again.close(); }
});

test("real App: a withdrawal left at the post step is dropped when Send is closed, and another wallet never sees it", async () => {
  const stored = new Map([draftEntry({ to: "bitcoin-destination", amount: 7 })]);
  // Another wallet opened in this browser: Send stays closed for it.
  const other = await gatedHarness({ initiallyActive: "wallet-b", stored: new Map(stored) });
  gatedRail(other);
  try {
    await other.activate("wallet-b"); await other.emit();
    assert.doesNotMatch(other.host.textContent, LEAVING);
    assert.equal(other.button("Continue"), undefined);
  } finally { await other.close(); }
  // Its own wallet finds it, and closing Send drops it.
  const app = await gatedHarness({ stored });
  gatedRail(app);
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, LEAVING);
    await app.click("Close Send");
    await app.settle(() => {});
    assert.equal(draftOf(app), null, "closed, it is not kept");
  } finally { await app.close(); }
  const later = await gatedHarness({ stored });
  gatedRail(later);
  try {
    await later.activate("wallet-a"); await later.emit();
    assert.doesNotMatch(later.host.textContent, LEAVING, "not opened again once closed");
  } finally { await later.close(); }
});

test("real App: a withdrawal filled in again asks again for an address already withdrawn to, and Use anyway keeps its amount", async () => {
  // Kept after Use anyway: the approval is not.
  const app = await gatedHarness({ stored: new Map([draftEntry({ to: "bitcoin-destination", amount: 7, reuse: true })]) });
  const made = gatedRail(app);
  app.wallet.withdrawals.addressUsed = async () => true;
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /You already withdrew to this address/);
    assert.equal(app.button("Slide to withdraw"), undefined);
    assert.deepEqual(made, []);
    await app.click("Use anyway");
    await app.click("Continue");
    assert.equal(app.host.querySelector("output[data-current-amount]")?.textContent, "7", "the amount filled in is kept");
  } finally { await app.close(); }
});

test("real App: a withdrawal whose outcome is unknown is not filled in again", async () => {
  const app = await gatedHarness({ controlSendTransition: true });
  gatedRail(app);
  app.wallet.withdrawals.withdraw = async () => { throw Object.assign(new Error("payment storage could not be confirmed"), { reviewPayment: true }); };
  try {
    await capturingTabs(async () => {
      await app.activate("wallet-a"); await app.emit();
      await toPostStep(app, "7");
      await app.click("Post on X");
      assert.ok(draftOf(app));
      await app.fill("Link to your post", POST_LINK);
      await app.click("Unlock withdrawals");
      await app.finishSendTransition();
      await app.settle(() => {});
      assert.match(app.host.textContent, /Check Activity before withdrawing again/);
      assert.equal(draftOf(app), null, "it may have gone: not offered again");
    });
  } finally { await app.close(); }
});

test("real App: closing a Send that did not keep the withdrawal leaves another tab's", async () => {
  const app = await gatedHarness();
  gatedRail(app);
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Send");
    await app.payTo("bitcoin-destination");
    // Another tab leaves its withdrawal at the post step meanwhile.
    app.stored.set(...draftEntry({ to: "bitcoin-destination", amount: 3 }));
    await app.click("Close Send");
    await app.settle(() => {});
    await app.click("Close Send");
    await app.settle(() => {});
    assert.equal(draftOf(app)?.amount, 3, "the other tab's stays");
  } finally { await app.close(); }
});

test("real App: a withdrawal left at the post step is not offered by a reload while the wallet has it, and is kept again when refused", async () => {
  const app = await gatedHarness({ controlSendTransition: true });
  gatedRail(app);
  let refuse;
  app.wallet.withdrawals.withdraw = () => new Promise((_resolve, reject) => { refuse = () => reject(paymentFailure("Bridge unreachable")); });
  try {
    await capturingTabs(async () => {
      await app.activate("wallet-a"); await app.emit();
      await toPostStep(app, "7");
      await app.click("Post on X");
      await app.fill("Link to your post", POST_LINK);
      await app.click("Unlock withdrawals");
      await app.finishSendTransition();
      // The wallet has it and has not answered: a reload now offers nothing.
      const reloaded = await gatedHarness({ stored: new Map(app.stored) });
      gatedRail(reloaded);
      try {
        await reloaded.activate("wallet-a"); await reloaded.emit();
        assert.doesNotMatch(reloaded.host.textContent, LEAVING, "nothing filled in");
      } finally { await reloaded.close(); }
      // Refused, making nothing: kept again, to try after a reload.
      await app.settle(() => refuse());
      await app.settle(() => {});
      assert.match(app.host.textContent, /Bridge unreachable/);
      assert.deepEqual([draftOf(app)?.to, draftOf(app)?.amount], ["bitcoin-destination", 7], "kept again");
    });
  } finally { await app.close(); }
});

test("real App: a refused withdrawal leaves a waiting withdrawal's kept Unlock alone", async () => {
  const app = await gatedHarness({ controlSendTransition: true });
  gatedRail(app);
  app.wallet.withdrawals.withdraw = async () => { throw paymentFailure("Bridge unreachable"); };
  try {
    await app.activate("wallet-a"); await app.emit();
    await toPostStep(app, "7");
    // Another tab left a waiting withdrawal's Unlock for X.
    app.stored.set(...draftEntry({ unlock: 41 }));
    await app.fill("Link to your post", POST_LINK);
    await app.click("Unlock withdrawals");
    await app.finishSendTransition();
    await app.settle(() => {});
    assert.match(app.host.textContent, /Bridge unreachable/);
    assert.deepEqual([draftOf(app)?.unlock, draftOf(app)?.to], [41, undefined], "the Unlock is kept, not replaced");
  } finally { await app.close(); }
});

test("real App: a refused withdrawal does not write over a prefill kept while the wallet had it", async () => {
  const app = await gatedHarness({ controlSendTransition: true });
  gatedRail(app);
  let refuse;
  app.wallet.withdrawals.withdraw = () => new Promise((_resolve, reject) => { refuse = () => reject(paymentFailure("Bridge unreachable")); });
  try {
    await capturingTabs(async () => {
      await app.activate("wallet-a"); await app.emit();
      await toPostStep(app, "7");
      await app.click("Post on X");
      await app.fill("Link to your post", POST_LINK);
      await app.click("Unlock withdrawals");
      await app.finishSendTransition();
      // Another tab leaves a withdrawal of its own at the post step.
      app.stored.set(...draftEntry({ to: "bitcoin-destination", amount: 3 }));
      await app.settle(() => refuse());
      await app.settle(() => {});
      assert.match(app.host.textContent, /Bridge unreachable/);
      assert.equal(draftOf(app)?.amount, 3, "the newer one stays");
    });
  } finally { await app.close(); }
});

test("real App: a withdrawal whose bridge cannot be reached keeps its destination and amount for Try again", async () => {
  const app = await gatedHarness({ controlSendTransition: true, stored: new Map([draftEntry({ to: "bitcoin-destination", amount: 7 })]) });
  const made = gatedRail(app);
  const status = app.wallet.withdrawals.status;
  let down = true;
  app.wallet.withdrawals.status = async (...args) => { if (down) throw new Error("Bridge unreachable"); return status(...args); };
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Bridge unreachable/);
    assert.ok(draftOf(app), "kept");
    down = false;
    await app.click("Try again");
    await app.settle(() => {});
    assert.equal(app.host.querySelector("output[data-current-amount]")?.textContent, "7", "the same amount");
    await app.click("Slide to withdraw");
    await app.fill("Link to your post", POST_LINK);
    await app.click("Unlock withdrawals");
    await app.finishSendTransition();
    assert.deepEqual(made, [["bitcoin-destination", 7, "token-1", false]]);
    assert.equal(draftOf(app), null);
  } finally { await app.close(); }
});

test("real App: a withdrawal whose draft storage would not keep goes out as any other", async () => {
  const app = await gatedHarness({ controlSendTransition: true });
  const made = gatedRail(app);
  const set = app.stored.set.bind(app.stored);
  app.stored.set = (key, value) => {
    if (key.startsWith("glass_withdrawal_draft")) throw new DOMException("Storage write blocked", "QuotaExceededError");
    return set(key, value);
  };
  try {
    await capturingTabs(async (opened) => {
      await app.activate("wallet-a"); await app.emit();
      await toPostStep(app, "7");
      await app.click("Post on X");
      assert.equal(opened.length, 1, "X opens all the same");
      assert.equal(draftOf(app), null, "nothing kept");
      await app.fill("Link to your post", POST_LINK);
      await app.click("Unlock withdrawals");
      await app.finishSendTransition();
      assert.deepEqual(made, [["bitcoin-destination", 7, "token-1", false]]);
    });
  } finally { await app.close(); }
});

test("real App: a waiting withdrawal's Unlock left for X opens again in Activity after a reload", async () => {
  const app = await gatedHarness({ stored: new Map([draftEntry({ unlock: 41 })]) });
  gatedRail(app);
  const asked = [];
  const status = app.wallet.withdrawals.status;
  app.wallet.withdrawals.status = async (...args) => { asked.push(args.at(-1)); return status(...args); };
  try {
    await capturingTabs(async () => {
      await app.activate("wallet-a"); await app.emit();
      assert.match(app.host.textContent, POST_STEP, "Activity's Unlock opens");
      assert.match(app.host.textContent, /Your waiting withdrawal is claimed/);
      assert.ok(asked.includes(41), "asked of the bridge the waiting withdrawal was made for");
      await app.click("Post on X");
      assert.equal(draftOf(app).unlock, 41);
      await app.click("Close");
      await app.settle(() => {});
      assert.doesNotMatch(app.host.textContent, POST_STEP);
      assert.equal(draftOf(app), null, "closed, it is not kept");
    });
  } finally { await app.close(); }
});

test("real App: an expired withdrawal is not filled in, and reading it never removes a fresh one", async () => {
  const [key, expired] = draftEntry({ to: "bitcoin-destination", amount: 7 }, { at: Date.now() - 25 * 60 * 60 * 1000 });
  const stored = new Map([[key, expired]]);
  // The moment it is read, another tab keeps a fresh one.
  const get = stored.get.bind(stored);
  let renewed = false;
  stored.get = (k) => {
    const value = get(k);
    if (k === key && value === expired && !renewed) {
      renewed = true;
      stored.set(...draftEntry({ to: "bitcoin-destination", amount: 3 }));
    }
    return value;
  };
  const app = await gatedHarness({ stored });
  gatedRail(app);
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(renewed, "the expired one was read");
    assert.doesNotMatch(app.host.textContent, LEAVING, "not filled in");
    assert.equal(JSON.parse(get(key)).amount, 3, "the fresh one stays");
  } finally { await app.close(); }
});

// A bridge whose status lacks the Lightning payout service offers no new
// withdrawal, but Activity still claims the ones already made.
test("real App: withdrawals already made are claimed while Withdraw is not offered", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const listed = [];
  let withdrawn = 0;
  app.wallet.getBalance = async () => ({ available: 20 });
  Object.assign(app.wallet.withdrawals, {
    available: false, configured: true, isAddress: async value => value === "bitcoin-destination", addressUsed: async () => false,
    states: async () => [{ id: 0, state: "unclaimed" }],
    list: async (...args) => { listed.push(args); return [{ id: 0, state: "acknowledged" }]; },
    status: async () => ({ owner: "wallet-a", min_value: 1, max_value: 20, gate: null }),
    withdraw: async () => { withdrawn += 1; },
  });
  try {
    await app.activate("wallet-a");
    await app.emit();
    assert.ok(listed.length >= 1, "Activity asked the bridge about the withdrawal and claimed it");
    assert.equal(app.button("Withdraw"), undefined, "no Withdraw in Activity");
    await app.click("Send");
    assert.equal(app.button("Withdraw"), undefined, "Send offers no withdrawal options");
    await app.payTo("bitcoin-destination");
    assert.equal(Boolean(app.button("Slide to withdraw")), false, "a Bitcoin address does not start a withdrawal");
    assert.equal(withdrawn, 0);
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
    assert.equal(app.host.querySelector("output[data-current-amount]")?.textContent, "2", "the amount chosen is kept");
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
      if (kind === "batch") await app.payMany("alice", "bob");
      else await app.payTo(kind === "withdrawal" ? "bitcoin-destination" : "alice");
      if (kind === "batch") { await app.amountFor(0, "2"); await app.amountFor(1, "3"); } else await app.amountKey("2");
      await app.click(label);
      assert.equal(finished, false);
      assert.equal(started, true, "the completed slide hands off immediately");
      assert.equal(app.button("Cancel sending"), undefined);
      assert.equal(app.pendingSendTransitions(), 1, "handoff schedules Activity without awaiting the wallet");
      assert.equal(app.button(label).dataset.confirmedLabel, "Sending", "handoff does not claim the payment is sent");
      await app.finishSendTransition();
      assert.equal(Boolean(app.button(label)), false, "the pad closes while the operation remains pending");
      // A payment shows in Activity as being sent at once (web/README.md,
      // Activity); a withdrawal's row comes from the bridge.
      if (kind === "withdrawal") assert.match(app.host.textContent, /No transactions yet/);
      else assert.equal([...app.host.querySelectorAll("li")].filter(li => /Sending…/.test(li.textContent)).length, kind === "batch" ? 2 : 1, "one Sending row a payment");
      assert.equal(finished, false);
      await app.settle(() => release());
      assert.equal(finished, true, "App continues owning the operation after the pad unmounts");
    } finally {
      await app.settle(() => release());
      await app.close();
    }
  });
}

// A send shows in Activity the moment it is accepted, as Sending, and the
// same row then reads as the wallet's own once the refresh after the wallet
// call lands (web/README.md, Activity): one row throughout, the very same
// element, never none and never two. A send the wallet refuses unpaid
// leaves no row.
const activityItems = (app, pattern) => [...app.host.querySelectorAll("li")].filter(li => pattern.test(li.textContent));
// The most rows matching `pattern` seen at once from now on, counted at
// every change to the page, an exiting row's fade included.
const watchRows = (app, pattern) => {
  let most = activityItems(app, pattern).length;
  const observer = new window.MutationObserver(() => { most = Math.max(most, activityItems(app, pattern).length); });
  observer.observe(app.host, { childList: true, subtree: true, characterData: true });
  return () => { observer.disconnect(); return Math.max(most, activityItems(app, pattern).length); };
};
for (const outcome of ["made", "refused"]) {
  test(`real App: a tip ${outcome === "made" ? "shows as Sending until its own row replaces it" : "refused unpaid leaves no Sending row"}`, async () => {
    const { activityHistory } = await import("../client/src/activity.js");
    let release;
    const making = new Promise(resolve => { release = resolve; });
    const tipped = [];
    const names = {
      resolve: async handle => ({ registered: true, handle, address: "b".repeat(64) }),
      forget: async () => true,
      tip: async (handle, amount) => {
        await making;
        if (outcome === "refused") throw paymentFailure("The tip service refused the tip");
        tipped.push({ handle, amount });
      },
      refresh: async () => [], list: async () => ({ tips: [] }),
    };
    const app = await harness({ initiallyActive: "wallet-a", names });
    app.wallet.getBalance = async () => ({ available: 20 });
    // The wallet's history, as GlassWallet.history gives it: the tip once
    // the wallet has made it.
    app.wallet.getHistory = async () => activityHistory({ history: tipped.map((t, i) => ({
      id: i, direction: "sent", amount: t.amount, counterparty: "b".repeat(64), coin: "c".repeat(64), nullifier: null,
      status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000, tip: t.handle,
    })), receipt: false, incoming: [], requests: [] });
    try {
      await app.activate("wallet-a"); await app.emit();
      await app.click("Send");
      await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@dave"); await app.click("Done");
      await app.amountKey("2");
      await app.click("Slide to fund tip");
      await app.click("Activity");
      const sending = activityItems(app, /Tip to @dave/);
      assert.equal(sending.length, 1, "the tip shows at once, while the wallet is still making it");
      assert.match(sending[0].textContent, /Sending…/);
      assert.equal(sending[0].querySelector("button"), null, "nothing to open on it");
      const watched = watchRows(app, /Tip to @dave/);
      await app.settle(() => release());
      await app.emit();
      await app.emit();
      assert.ok(watched() <= 1, "never two rows for the tip");
      if (outcome === "made") {
        const rows = activityItems(app, /Tip to @dave/);
        assert.equal(rows.length, 1, "its own row alone, once the wallet made it");
        assert.ok(rows[0] === sending[0], "the same row, updated in place");
        assert.ok(sending[0].isConnected);
        assert.doesNotMatch(rows[0].textContent, /Sending…/);
        assert.ok(rows[0].querySelector("button"), "and now opens, as the tip's own row");
      } else {
        assert.equal(activityItems(app, /Tip to @dave|Sending…/).length, 0, "a tip refused unpaid leaves no row");
        assert.match(app.host.textContent, /The tip service refused the tip/);
      }
    } finally {
      await app.settle(() => release());
      await app.close();
    }
  });
}

test("real App: a payment shows as Sending until its own row replaces it", async () => {
  let release;
  const making = new Promise(resolve => { release = resolve; });
  const transfers = [];
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.getBalance = async () => ({ available: 20 });
  app.wallet.pay = async () => {
    await making;
    transfers.push({ id: "1", coin: "out", direction: "OUTGOING", counterparty: "alice", amount: 2, status: "COMPLETED", memo: "", created: "2026-12-20T00:00:00.000Z" });
  };
  app.wallet.getHistory = async () => ({ transfers: [...transfers], requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.click("Send"); await app.payTo("alice"); await app.amountKey("2");
    await app.click("Slide to send");
    await app.click("Activity");
    const [sending] = activityItems(app, /Sending…/);
    assert.ok(sending, "the payment shows at once");
    assert.equal(activityItems(app, /₿ 2/).length, 1);
    const watched = watchRows(app, /₿ 2/);
    await app.settle(() => release());
    await app.emit();
    await app.emit();
    assert.ok(watched() <= 1, "never two rows for the payment");
    assert.equal(activityItems(app, /Sending…/).length, 0, "it no longer reads Sending");
    const rows = activityItems(app, /₿ 2/);
    assert.equal(rows.length, 1, "the payment's own row alone stands for it");
    assert.ok(rows[0] === sending, "the same row, updated in place");
    assert.ok(sending.isConnected);
  } finally {
    await app.settle(() => release());
    await app.close();
  }
});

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
      if (kind === "batch") await app.payMany("alice", "bob");
      else await app.payTo(kind === "withdrawal" ? "bitcoin-destination" : "alice");
      if (kind === "batch") { await app.amountFor(0, "2"); await app.amountFor(1, "3"); } else await app.amountKey("2");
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
      await app.activate("wallet-a"); await app.click("Send");
      if (batch) await app.payMany("alice", "bob"); else await app.payTo("alice");
      if (batch) { await app.amountFor(0, "2"); await app.amountFor(1, "3"); } else await app.amountKey("2");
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
        assert.equal(Boolean(app.listed("old-payee…old-payee")), false, "the previous wallet lifetime's payment must not be restored");
        assert.ok(app.button("Onboard someone new"), "the replacement starts on Send to");
      } finally { await app.close(); }
    });
  }
}

// A direct tip's label is its payment's own (web/README.md, Tips): paying
// a handle's new wallet, which forgets the bundle kept for its old one,
// leaves the earlier tip reading "Tip to @dave".
test("real App: an earlier tip to @dave keeps its label after paying @dave's new wallet", async () => {
  const { activityHistory } = await import("../client/src/activity.js");
  const calls = [];
  let changed = true;
  const names = {
    resolve: async handle => {
      calls.push(["resolve", handle]);
      if (changed) throw Object.assign(new Error("changed"), { namesCode: "key_changed" });
      return { registered: true, handle, address: "b".repeat(64) };
    },
    forget: async handle => { calls.push(["forget", handle]); changed = false; return true; },
    tip: async (handle, amount, { route, address }) => { calls.push(["tip", handle, amount, route, address]); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  // The wallet's history, as GlassWallet.history gives it: a tip to @dave's
  // old wallet, paid before @dave linked another.
  app.wallet.getHistory = async () => activityHistory({ history: [{
    id: 0, direction: "sent", amount: 5, counterparty: "a".repeat(64), coin: "c".repeat(64), nullifier: null,
    status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000, tip: "dave",
  }], receipt: false, incoming: [], requests: [] });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Tip to @dave/);
    await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@dave"); await app.click("Done");
    assert.match(app.host.textContent, /@dave's wallet changed since you last tipped them/);
    await app.amountKey("2");
    await app.click("Check @dave's new wallet");
    await act(async () => { await tick(); await tick(); });
    const checked = [["resolve", "dave"], ["forget", "dave"], ["resolve", "dave"]];
    assert.deepEqual(calls, checked, "checking the new wallet does not tip it");
    assert.match(app.host.textContent, /Their wallet · /);
    await app.click("Slide to fund tip");
    assert.deepEqual(calls, [...checked, ["tip", "dave", 2, "registered", "b".repeat(64)]], "only the confirmed new wallet is tipped");
    await app.click("Activity"); await app.emit();
    assert.match(app.host.textContent, /Tip to @dave/);
    assert.equal(app.button("Sent"), undefined, "the row does not read Sent");
    assert.doesNotMatch(app.host.textContent, /(^|[^@\w])Sent(?!\w)/);
  } finally { await app.close(); }
});

// With X tips and no handle linked, the wallet offers the link where tips
// come up (web/README.md, X handles): on Contacts, under Received's X tips,
// and once a tip is sent, until that line is dismissed for good.
test("real App: with no X handle linked, Contacts, Received's X tips and a tip sent offer Link your X account", async () => {
  const names = {
    resolve: async handle => ({ registered: true, handle, address: "b".repeat(64) }),
    forget: async () => true,
    tip: async () => {},
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const transfers = [{ id: "1", coin: "in", direction: "INCOMING", counterparty: "someone", amount: 4, status: "COMPLETED", memo: "INCOMING PAYMENT", created: "2026-11-20T00:00:00.000Z" }];
  const prompt = /Link your X account to receive tips/;
  const tip = async (app) => {
    await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@dave"); await app.click("Done");
    await app.amountKey("2");
    await app.click("Slide to fund tip");
    await app.click("Activity"); await app.emit();
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Contacts");
    const you = app.host.querySelector('section[aria-label="You"]');
    assert.deepEqual([...you.querySelectorAll("button")].map(button => button.getAttribute("aria-label")), ["Share my contact", "Link your X account"]);
    assert.match(you.textContent, /Others add you as a contact with it/, "no handle linked: the card's own subtitle");
    assert.doesNotMatch(you.textContent, /Tips to your X handles come here/);
    assert.match(you.textContent, /Link your X account/, "the link chip");
    await app.click("Link your X account");
    assert.ok(app.button("Sign in with X"), "the claim's sign-in, as Settings' Link X handle opened it");
    await app.click("Close Claim tips");
    // Received's X tips with none received offers the link, in place of
    // the line any other type with nothing listed shows.
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, prompt, "no tip sent yet");
    await filterActivity(app, "Received");
    await chooseType(app, "X tips");
    assert.match(app.host.textContent, /No tips received yet/);
    assert.doesNotMatch(app.host.textContent, /Nothing received under X tips/);
    await app.click("Link your X account");
    assert.ok(app.button("Sign in with X"));
    await app.click("Close Claim tips");
    // A tip sent offers it once more, in Activity, until dismissed.
    await tip(app);
    assert.match(app.host.textContent, prompt);
    await app.click("Link");
    assert.ok(app.button("Sign in with X"));
    await app.click("Close Claim tips");
    await app.click("Dismiss");
    assert.doesNotMatch(app.host.textContent, prompt);
    assert.equal(app.stored.get("glass_tip_link_prompt_dismissed"), "true", "kept in this browser");
  } finally { await app.close(); }
  // Dismissed, it is not offered again.
  const again = await harness({ initiallyActive: "wallet-a", names, stored: app.stored });
  again.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await again.activate("wallet-a"); await again.emit();
    await tip(again);
    assert.doesNotMatch(again.host.textContent, prompt);
  } finally { await again.close(); }
});

// A wallet with no activity at all keeps Activity's filter where the link
// is offered (web/README.md, X handles): All says there is nothing yet, and
// Received's X tips offers Link your X account.
test("real App: an empty wallet with no X handle linked reaches Received's X tips and its Link", async () => {
  const names = { refresh: async () => [], list: async () => ({ tips: [] }) };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.match(app.host.textContent, /No transactions yet/);
    await filterActivity(app, "Received");
    assert.match(app.host.textContent, /No received payments yet/, "all types");
    await app.click("Link your X account");
    assert.ok(app.button("Sign in with X"), "all types offer the link too");
    await app.click("Close Claim tips");
    await chooseType(app, "X tips");
    assert.match(app.host.textContent, /No tips received yet/);
    assert.doesNotMatch(app.host.textContent, /Nothing received under X tips/);
    await app.click("Link your X account");
    assert.ok(app.button("Sign in with X"), "the claim's sign-in");
  } finally { await app.close(); }
});

// A search typed in a wallet with history waits, hidden, in one with none:
// it narrows nothing there, so Received's X tips keeps its Link.
test("real App: a search left in another wallet does not hide an empty wallet's Link your X account", async () => {
  const names = { refresh: async () => [], list: async () => ({ tips: [] }) };
  let transfers = [{ id: "1", coin: "in", direction: "INCOMING", counterparty: "someone", amount: 4, status: "COMPLETED", memo: "INCOMING PAYMENT", created: "2026-11-20T00:00:00.000Z" }];
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await app.click("Search activity");
    await app.fill("Search activity", "zzz");
    assert.match(app.host.textContent, /No activity matches “zzz”/);
    transfers = [];
    await app.activate("wallet-b"); await app.emit();
    await app.click("Activity");
    assert.equal(app.host.querySelector('input[aria-label="Search activity"]'), null, "nothing to search");
    await filterActivity(app, "Received");
    await chooseType(app, "X tips");
    assert.doesNotMatch(app.host.textContent, /No activity matches/);
    assert.match(app.host.textContent, /No tips received yet/);
    await app.click("Link your X account");
    assert.ok(app.button("Sign in with X"), "the claim's sign-in");
  } finally { await app.close(); }
});

// A tip list sent from Send to multiple recipients offers the link as one
// tip does (web/README.md, X handles).
test("real App: a tip list sent offers Link your X account", async () => {
  let saved = null;
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    batchLimits: async () => ({ balance: 100, escrows: 3 }),
    loadTipBatch: async () => ({ draft: saved, ids: [], delivery: [] }),
    saveTipBatch: async (draft) => { saved = draft; },
    clearTipBatch: async () => { saved = null; },
    sendTipBatch: async () => {},
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getBalance = async () => ({ available: 100 });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    for (const handle of ["alice", "bob"]) {
      await app.fill("Contact or X @handle", `@${handle}`);
      await app.click(`Choose @${handle}`);
    }
    await app.click("Continue with 2");
    for (const [index, amount] of [2, 3].entries()) await app.amountFor(index, String(amount));
    await app.click("Slide to send 2 payments");
    await app.settle(() => {});
    await new Promise((resolve) => setTimeout(resolve, 460));
    await app.settle(() => {});
    assert.equal(saved, null, "the list was sent and cleared");
    assert.match(app.host.textContent, /Link your X account to receive tips/);
  } finally { await app.close(); }
});

// Activity's history with the tips `tipped` made (`tipRecord`), newest
// first, as the wallet lists a tip's payment: marked by the handle it tipped.
function withTips(app, tipped) {
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => {
    const listed = await history(...args);
    return { ...listed, transfers: [...tipped, ...listed.transfers] };
  };
}
function tipRecord(tipped, handle, amount = 2) {
  const n = tipped.length;
  tipped.unshift({ id: `tip-${n}`, coin: `tip-coin-${n}`, direction: "OUTGOING", counterparty: `tip-address-${n}`, status: "COMPLETED", amount, created: new Date(Date.UTC(2026, 11, 1, 0, n)).toISOString(), tipHandle: handle });
}
// The line under a tip's row in Activity offering to save `handle`, and
// the row it is under.
const tipSaveLine = (app, handle) => app.host.querySelector(`[role="group"][aria-label="Save @${handle} to contacts"]`);
const tipSaveRow = (app, handle) => tipSaveLine(app, handle)?.closest("li");

// A tip list's outcome offers, under each of its tips' rows in Activity, to
// save that tip's handle where it is not saved (web/README.md, Saved X
// contacts): one tap saves that handle, leaving the others offered; the ×
// dismisses the whole outcome's offer; nothing is offered when all are saved.
test("real App: a tip list sent offers Save @handle to contacts under each of its tips not saved", async () => {
  let saved = null;
  const tipped = [];
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    batchLimits: async () => ({ balance: 100, escrows: 5 }),
    loadTipBatch: async () => ({ draft: saved, ids: [], delivery: [] }),
    saveTipBatch: async (draft) => { saved = draft; },
    clearTipBatch: async () => { saved = null; },
    sendTipBatch: async (draft) => { for (const r of draft.recipients) tipRecord(tipped, r.handle); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getBalance = async () => ({ available: 100 });
  withTips(app, tipped);
  const sendList = async (handles) => {
    await app.click("Send");
    await app.click("Send to multiple recipients");
    for (const handle of handles) {
      await app.fill("Contact or X @handle", `@${handle}`);
      await app.click(`Choose @${handle}`);
    }
    await app.click(`Continue with ${handles.length}`);
    for (const index of handles.keys()) await app.amountFor(index, "2");
    await app.click(`Slide to send ${handles.length} payments`);
    await app.settle(() => {});
    await new Promise((resolve) => setTimeout(resolve, 460));
    await app.settle(() => {});
  };
  try {
    await app.activate("wallet-a");
    await sendList(["robin_linus", "therealyingtong"]);
    assert.equal(saved, null, "the list was sent");
    assert.doesNotMatch(app.host.textContent, /to contacts/, "every handle on it is saved: nothing offered");
    await sendList(["alice", "bob", "robin_linus"]);
    await app.click("Activity"); await app.emit();
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), undefined, "nothing saved without the tap");
    assert.match(tipSaveRow(app, "alice")?.textContent ?? "", /Tip to @alice/, "alice's line is under her tip's row");
    assert.match(tipSaveRow(app, "bob")?.textContent ?? "", /Tip to @bob/, "and bob's under his");
    assert.equal(tipSaveLine(app, "robin_linus"), null, "a saved handle is not offered");
    assert.equal(app.button("Save to contacts"), undefined, "Activity has no line saving them all");
    await app.click("Save @alice to contacts");
    await act(async () => { await tick(); await tick(); });
    const book = JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")));
    assert.deepEqual(book.contacts.at(-1), { handle: "alice" }, "that handle alone is saved");
    assert.equal(book.list, null, "the list's offer is not answered while bob is offered");
    assert.equal(tipSaveLine(app, "alice"), null, "gone once saved");
    assert.ok(tipSaveLine(app, "bob"), "bob is still offered");
    await app.click("Save @bob to contacts");
    await act(async () => { await tick(); await tick(); });
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts.slice(-2), [{ handle: "alice" }, { handle: "bob" }]);
    assert.doesNotMatch(app.host.textContent, /to contacts/, "every one saved: nothing offered");
    // The × dismisses the outcome's offer, every handle of it.
    await sendList(["carol", "erin"]);
    await app.click("Activity"); await app.emit();
    assert.ok(tipSaveLine(app, "carol") && tipSaveLine(app, "erin"));
    await app.click(tipSaveLine(app, "carol").querySelector('button[aria-label="Dismiss save to contacts"]'));
    await act(async () => { await tick(); await tick(); });
    assert.equal(tipSaveLine(app, "carol"), null);
    assert.equal(tipSaveLine(app, "erin"), null, "the × dismisses both");
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts.slice(-2), [{ handle: "alice" }, { handle: "bob" }], "nothing saved");
  } finally { await app.close(); }
});

// A tip list reopened on tips the wallet created (its saved payment IDs,
// as after a send whose outcome was unknown) offers the link as a list
// sent does (web/README.md, X handles).
test("real App: a tip list reopened on tips the wallet created offers Link your X account", async () => {
  const saved = { id: "f".repeat(32), recipients: [{ handle: "alice", route: "escrow", address: null, name: "", amount: 2 }] };
  const names = {
    batchAvailable: true,
    loadTipBatch: async () => ({ draft: saved, ids: ["payment-1"], delivery: [{ escrow: { status: "waiting", handle: "alice" } }] }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const prompt = /Link your X account to receive tips/;
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, prompt, "no tip known sent yet");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    await app.click("Open tip list");
    assert.match(app.host.textContent, /The wallet created the tip/);
    assert.match(app.host.textContent, prompt);
    assert.ok(app.button("Save @alice to contacts"), "the list's outcome offers saving its handle");
    await app.click("Close Tip a list on X");
    await app.click("Activity");
    assert.match(app.host.textContent, prompt, "and in Activity");
  } finally { await app.close(); }
});

// A paid tip list's offer to save its handles, once dismissed, is kept
// with the list's id (`glass_x_contacts`, its `list`): the list reopened does not
// offer it again (web/README.md, Saved X contacts).
test("real App: a paid tip list reopened does not offer Save to contacts dismissed before", async () => {
  const saved = { id: "f".repeat(32), recipients: [{ handle: "alice", route: "escrow", address: null, name: "", amount: 2 }] };
  const names = {
    batchAvailable: true,
    loadTipBatch: async () => ({ draft: saved, ids: ["payment-1"], delivery: [{ escrow: { status: "waiting", handle: "alice" } }] }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_tip_batch", JSON.stringify({ draft: saved, install: null }));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Send");
    await app.click("Send to multiple recipients");
    await app.click("Open tip list");
    await app.click("Dismiss save to contacts");
    await act(async () => { await tick(); await tick(); });
    assert.equal(app.button("Save @alice to contacts"), undefined);
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))), {
      contacts: [{ handle: "therealyingtong" }, { handle: "robin_linus" }, { handle: "liameagen" }, { handle: "lucidLuckyLee" }], removed: [], list: saved.id,
    }, "the answer is kept with the list, and nothing saved: the starters");
    await app.click("Close Tip a list on X");
    await app.click("Open tip list");
    assert.match(app.host.textContent, /The wallet created the tip/);
    assert.equal(app.button("Save @alice to contacts"), undefined, "reopened, the list offers nothing again");
    await app.click("Close Tip a list on X");
    await app.click("Activity");
    assert.equal(app.button("Save @alice to contacts"), undefined, "nor does Activity");
  } finally { await app.close(); }
});

// Send's tip list, paid, reports its id with the tips: its offer to save
// the handles, dismissed in Activity, is kept with the list, so the list
// reopened when the paid draft could not be cleared does not offer it
// again (web/README.md, Saved X contacts).
test("real App: a tip list paid from Send whose draft stays keeps a dismissed Save to contacts dismissed", async () => {
  let saved = null;
  let sent = false;
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    batchLimits: async () => ({ balance: 100, escrows: 3 }),
    loadTipBatch: async () => ({ draft: saved, ids: sent ? ["payment-1", "payment-2"] : [], delivery: sent ? ["alice", "bob"].map((handle) => ({ escrow: { status: "waiting", handle } })) : [] }),
    saveTipBatch: async (draft) => {
      saved = draft;
      app.stored.set(metadataKey("wallet-a", "glass_x_tip_batch"), JSON.stringify({ draft, install: null }));
    },
    clearTipBatch: async () => { throw new Error("clear failed"); },
    sendTipBatch: async (draft) => { sent = true; for (const r of draft.recipients) tipRecord(tipped, r.handle); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const tipped = [];
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getBalance = async () => ({ available: 100 });
  withTips(app, tipped);
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    for (const handle of ["alice", "bob"]) {
      await app.fill("Contact or X @handle", `@${handle}`);
      await app.click(`Choose @${handle}`);
    }
    await app.click("Continue with 2");
    for (const index of [0, 1]) await app.amountFor(index, "2");
    await app.click("Slide to send 2 payments");
    await app.settle(() => {});
    await new Promise((resolve) => setTimeout(resolve, 460));
    await app.settle(() => {});
    assert.ok(sent && saved, "paid, and the draft could not be cleared");
    await app.click("Activity"); await app.emit();
    await app.click(tipSaveLine(app, "bob").querySelector('button[aria-label="Dismiss save to contacts"]'));
    await act(async () => { await tick(); await tick(); });
    assert.equal(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).list, saved.id, "the answer is kept with the list's id");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    await app.click("Open tip list");
    assert.match(app.host.textContent, /The wallet created all 2 tips/);
    assert.equal(app.button("Save to contacts"), undefined, "reopened, the list offers nothing again");
  } finally { await app.close(); }
});

// Two saves under a tip list's rows made at once, each before the other
// is saved, still answer the list's offer: whether every handle is saved
// is decided in each save's own write, so the later one keeps the answer
// with the list's id (web/README.md, Saved X contacts).
test("real App: two Save @handle to contacts made at once answer the tip list's offer", async () => {
  let saved = null;
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    batchLimits: async () => ({ balance: 100, escrows: 3 }),
    loadTipBatch: async () => ({ draft: saved, ids: [], delivery: [] }),
    saveTipBatch: async (draft) => {
      saved = draft;
      app.stored.set(metadataKey("wallet-a", "glass_x_tip_batch"), JSON.stringify({ draft, install: null }));
    },
    clearTipBatch: async () => { throw new Error("clear failed"); },
    sendTipBatch: async (draft) => { for (const r of draft.recipients) tipRecord(tipped, r.handle); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const tipped = [];
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getBalance = async () => ({ available: 100 });
  withTips(app, tipped);
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    for (const handle of ["alice", "bob"]) {
      await app.fill("Contact or X @handle", `@${handle}`);
      await app.click(`Choose @${handle}`);
    }
    await app.click("Continue with 2");
    for (const index of [0, 1]) await app.amountFor(index, "2");
    await app.click("Slide to send 2 payments");
    await app.settle(() => {});
    await new Promise((resolve) => setTimeout(resolve, 460));
    await app.settle(() => {});
    assert.ok(saved, "the list stays saved");
    await app.click("Activity"); await app.emit();
    const alice = app.button("Save @alice to contacts");
    const bob = app.button("Save @bob to contacts");
    assert.ok(alice && bob);
    // Both tapped in one render: each sees the other's handle unsaved.
    await act(async () => { alice.click(); bob.click(); await tick(); });
    await act(async () => { await tick(); await tick(); });
    const book = JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")));
    assert.deepEqual(book.contacts.slice(-2).map((c) => c.handle).sort(), ["alice", "bob"], "both saved");
    assert.equal(book.list, saved.id, "the list's offer is answered");
    assert.doesNotMatch(app.host.textContent, /to contacts/, "nothing offered");
  } finally { await app.close(); }
});

// An answer from a tip list no longer saved (left open in an older tab
// while another tab cleared it, paid another and answered that one's offer)
// still saves its handles, but keeps the newer list's answer (`list`): the
// newer list reopened does not offer its handles again (web/README.md,
// Saved X contacts).
test("real App: answering an older tip list's Save to contacts keeps the saved list's answer", async () => {
  const older = { id: "a".repeat(32), recipients: [{ handle: "alice", route: "escrow", address: null, name: "", amount: 2 }] };
  const newer = { id: "b".repeat(32), recipients: [{ handle: "bob", route: "escrow", address: null, name: "", amount: 2 }] };
  for (const [answer, contacts] of [["Dismiss save to contacts", [{ handle: "dave" }]], ["Save @alice to contacts", [{ handle: "dave" }, { handle: "alice" }]]]) {
    const names = {
      batchAvailable: true,
      loadTipBatch: async () => ({ draft: older, ids: ["payment-1"], delivery: [{ escrow: { status: "waiting", handle: "alice" } }] }),
      refresh: async () => [], list: async () => ({ tips: [] }),
    };
    const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_x_tip_batch", JSON.stringify({ draft: newer, install: null }));
      metadata.setItem("glass_x_contacts", JSON.stringify({ contacts: [{ handle: "dave" }], removed: [], list: newer.id }));
    } });
    try {
      await app.activate("wallet-a"); await app.emit();
      await app.click("Send");
      await app.click("Send to multiple recipients");
      await app.click("Open tip list");
      await app.click(answer);
      await act(async () => { await tick(); await tick(); });
      assert.equal(app.button("Save @alice to contacts"), undefined, `${answer}: the offer is answered here`);
      assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))), {
        contacts, removed: [], list: newer.id,
      }, `${answer}: the saved list's answer is kept`);
    } finally { await app.close(); }
  }
});

// A save that fails says why next to the action, in the tip list's page,
// and Retry saves once it can (web/README.md, Saved X contacts).
test("real App: a failed save to contacts shows its error by the action in the tip list, and Retry saves", async () => {
  const saved = { id: "e".repeat(32), recipients: [{ handle: "alice", route: "escrow", address: null, name: "", amount: 2 }] };
  const names = {
    batchAvailable: true,
    loadTipBatch: async () => ({ draft: saved, ids: ["payment-1"], delivery: [{ escrow: { status: "waiting", handle: "alice" } }] }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Send");
    await app.click("Send to multiple recipients");
    await app.click("Open tip list");
    app.blockXContactWrites();
    await app.click("Save @alice to contacts");
    await act(async () => { await tick(); await tick(); });
    const alert = [...app.host.querySelectorAll('[role="alert"]')].find((el) => /Could not save to contacts/.test(el.textContent));
    assert.ok(alert, "the error is shown where the action was");
    assert.match(alert.textContent, /Storage write blocked/, "with its reason");
    assert.ok(app.button("Retry"), "and a way to retry");
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), undefined);
    app.recover();
    await app.click("Retry");
    await act(async () => { await tick(); await tick(); });
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts.at(-1), { handle: "alice" });
    assert.equal(app.button("Retry"), undefined, "gone once saved");
    assert.doesNotMatch(app.host.textContent, /to contacts/);
  } finally { await app.close(); }
});

// The line a tip sent offers belongs to the wallet that sent it: another
// wallet shown since is not offered it (web/README.md, X handles).
test("real App: a tip sent in one wallet offers no Link your X account in the next", async () => {
  const names = {
    resolve: async handle => ({ registered: true, handle, address: "b".repeat(64) }),
    tip: async () => {},
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const prompt = /Link your X account to receive tips/;
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@dave"); await app.click("Done");
    await app.amountKey("2");
    await app.click("Slide to fund tip");
    await app.click("Activity"); await app.emit();
    assert.match(app.host.textContent, prompt, "wallet A sent the tip");
    await app.activate("wallet-b"); await app.emit();
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, prompt, "wallet B sent none");
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, prompt, "the tip was sent in a wallet frame retired since");
  } finally { await app.close(); }
});

// A tip goes by the route Tip on X showed (web/README.md, Tips): one
// confirmed for escrow, refused because @erin linked a wallet in between,
// sends nothing; Send checks the handle again, amount kept, and shows the
// wallet it goes to now, which needs its own confirmation.
test("real App: a tip confirmed for escrow is checked again once the handle's route changed", async () => {
  const calls = [];
  let linked = false;
  const names = {
    resolve: async handle => {
      calls.push(["resolve", handle]);
      return linked ? { registered: true, handle, address: "e".repeat(64) } : { registered: false, handle, address: null };
    },
    tip: async (handle, amount, { route, address }) => {
      calls.push(["tip", handle, amount, route, address]);
      if (route === "registered") return;
      linked = true;
      throw Object.assign(new Error("changed"), { namesCode: "route_changed", paymentOutcome: "not-made" });
    },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@erin"); await app.click("Done");
    assert.match(app.host.textContent, /No linked wallet · held by the tip service/);
    assert.equal(app.host.querySelector('input[aria-label="X handle"]')?.value, "erin", "the handle opens its tip review");
    assert.equal(app.button("Slide to fund gift"), undefined, "a tip has no gift funding action");
    await app.amountKey("4");
    assert.equal(app.host.querySelector('output[aria-label="Amount"]')?.value, "4", "with the amount typed on the keypad");
    assert.deepEqual(calls, [["resolve", "erin"]], "a handle entered on Send is shown, not tipped");
    assert.equal(app.pendingSendTransitions(), 0, "nothing is handed over before the slide");
    await app.click("Slide to fund tip");
    assert.deepEqual(calls, [["resolve", "erin"], ["tip", "erin", 4, "escrow", null], ["resolve", "erin"]], "the handle is read afresh");
    assert.equal(app.pendingSendTransitions(), 0, "Send stays open");
    const alert = app.host.querySelector('[role="alert"]');
    assert.match(alert?.textContent ?? "", /@erin's tip route changed\. Nothing was sent\./);
    assert.match(app.host.textContent, /Their wallet · /);
    assert.doesNotMatch(app.host.textContent, /No linked wallet/);
    assert.equal(app.host.querySelector('output[aria-label="Amount"]')?.value, "4", "the amount typed is kept");
    assert.equal(calls.length, 3, "the new route is not tipped by itself");
    assert.equal(app.button("Slide to fund tip").getAttribute("aria-disabled"), null, "the new route has its own fresh slide");
    await app.click("Slide to fund tip");
    assert.deepEqual(calls.at(-1), ["tip", "erin", 4, "registered", "e".repeat(64)], "the new slide pays the route shown");
    await app.finishSendTransition();
    assert.equal(app.host.querySelector("input[aria-label='X handle']"), null, "Send has closed");
  } finally { await app.close(); }
});

test("real App: Enter resolves the edited tip handle and a completed slide funds it only once", async () => {
  const resolved = [], paid = [];
  const names = {
    resolve: async handle => {
      resolved.push(handle);
      return { registered: false, handle, address: null };
    },
    tip: async (handle, amount, { route, address }) => { paid.push([handle, amount, route, address]); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@erin"); await app.click("Done");
    assert.match(app.host.textContent, /No linked wallet · held by the tip service/);
    const tipSlide = () => app.button("Slide to fund tip");
    assert.equal(tipSlide().getAttribute("aria-disabled"), "true", "a resolved tip needs an amount");
    await app.amountKey("4");
    assert.equal(tipSlide().getAttribute("aria-disabled"), null);
    await app.fill("X handle", "@dave");
    assert.equal(tipSlide().getAttribute("aria-disabled"), "true", "the previous route cannot fund the edited handle");
    const form = app.host.querySelector('input[aria-label="X handle"]').form;
    await app.settle(() => form.requestSubmit());
    assert.deepEqual(resolved, ["erin", "dave"]);
    assert.match(app.host.textContent, /No linked wallet · held by the tip service/);
    assert.deepEqual(paid, [], "Enter checks the edited handle and sends nothing");
    assert.equal(tipSlide().getAttribute("aria-disabled"), null, "the checked route can now be funded");
    const slide = tipSlide();
    await app.settle(() => { slide.click(); slide.click(); });
    assert.deepEqual(paid, [["dave", 4, "escrow", null]], "a repeated completion does not hand over another tip");
    await app.finishSendTransition();
  } finally { await app.close(); }
});

// A registered handle whose bundle this wallet does not keep is shown by
// its wallet with no address, and the tip names the account shown: only
// the tip takes a bundle.
test("real App: a tip to a registered handle with no kept address is paid by the account shown", async () => {
  const calls = [];
  const names = {
    resolve: async handle => {
      calls.push(["resolve", handle]);
      return { registered: true, handle, address: null, user_id: "9", key: "e".repeat(64), name: "Erin", kept: false, last_resort: false, exhausted: false };
    },
    tip: async (handle, amount, { route, address, account }) => { calls.push(["tip", handle, amount, route, address, account]); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@erin"); await app.click("Done");
    assert.match(app.host.textContent, /Their wallet · address assigned when you tip/);
    await app.amountKey("4");
    assert.deepEqual(calls, [["resolve", "erin"]], "showing the handle takes no bundle");
    await app.click("Slide to fund tip");
    assert.equal(JSON.stringify(calls.at(-1)), JSON.stringify(["tip", "erin", 4, "account", null, { user_id: "9", key: "e".repeat(64) }]));
    await app.finishSendTransition();
  } finally { await app.close(); }
});

test("real App: tips sent from Send to multiple recipients resume from the saved list after a route change, and recover after reload", async () => {
  let saved = null, paymentIds = [], sent = 0, sends = 0, linked = false, readFails = false;
  const amounts = [2, 5, 11];
  const names = {
    batchAvailable: true,
    resolve: async (handle) => handle === "alice" || (handle === "bob" && linked)
      ? { handle, registered: true, address: (handle === "alice" ? "a" : "b").repeat(64) }
      : { handle, registered: false, address: null },
    batchLimits: async () => ({ balance: 100, escrows: 3 }),
    loadTipBatch: async () => {
      if (readFails) throw new Error("storage unavailable until reload");
      return {
        draft: saved, ids: paymentIds,
        delivery: [
          { payment: { proof_delivered: true } },
          { payment: { handoff_delivered: true } },
          { escrow: { status: "waiting", handle: "carol" } },
        ],
      };
    },
    saveTipBatch: async (draft) => { assert.equal(saved, null); saved = draft; },
    clearTipBatch: async (id) => { assert.equal(saved.id, id); saved = null; },
    sendTipBatch: async (draft) => {
      sends++;
      assert.equal(saved, draft, "save the confirmed intent before invoking payment");
      assert.deepEqual(Array.from(draft.recipients, (r) => r.handle), ["alice", "bob", "carol"]);
      assert.deepEqual(Array.from(draft.recipients, (r) => r.amount), amounts);
      // Bob linked a wallet once the list was confirmed for his escrow.
      if (draft.recipients[1].route !== "registered") {
        linked = true;
        throw Object.assign(new Error("changed"), { namesCode: "route_changed", tipHandle: "bob", paymentOutcome: "not-made" });
      }
      paymentIds = [10, 11, 12];
      sent += 3;
      readFails = true;
      // The browser wrapper cannot establish the result in this turn.
      throw Object.assign(new Error("response unavailable"), { paymentOutcome: "unknown" });
    },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  // Send to multiple recipients' Contacts, a handle typed and added.
  const addHandle = async (app, handle) => {
    await app.fill("Contact or X @handle", `@${handle}`);
    await app.click(`Choose @${handle}`);
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getBalance = async () => ({ available: 100 });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    for (const handle of ["alice", "bob", "carol"]) await addHandle(app, handle);
    await app.click("Continue with 3");
    for (const [index, amount] of amounts.entries()) await app.amountFor(index, String(amount));
    assert.match(app.host.textContent, /Tip on X · Direct/);
    assert.equal(sends, 0);
    await app.click("Slide to send 3 payments");
    assert.equal(sends, 1);
    assert.equal(sent, 0);
    // The review gives way to the wallet once the send is handed off.
    await app.settle(() => {});
    await new Promise((resolve) => setTimeout(resolve, 460));
    await app.settle(() => {});
    assert.ok(saved, "the tips that did not go stay saved");
    assert.match(app.host.textContent, /Tips not sent/);
    assert.match(app.host.textContent, /@bob's tip route changed/);
    await app.click("Open tip list");
    assert.match(app.host.textContent, /3 recipients · 18 sats total/);
    // The list saved is resumed as confirmed, and refused again.
    await app.click("Resume send");
    assert.equal(sends, 2);
    assert.match(app.host.textContent, /@bob's tip route changed/);
    assert.equal(app.button("Resume send").disabled, true, "the saved routes need a fresh review");
    await app.click("Edit and review");
    const tipAmounts = () => [...app.host.querySelectorAll('input[aria-label^="Sats for @"]')]
      .map((input) => [input.getAttribute("aria-label").slice("Sats for ".length), input.value]);
    assert.deepEqual(tipAmounts(), [["@alice", "2"], ["@bob", "5"], ["@carol", "11"]]);
    const handles = app.host.querySelector('textarea[aria-label="X handles"]');
    await app.settle(() => handles.focus());
    await app.fill("X handles", "@CARO, @Bob @alice @BOB");
    assert.deepEqual(tipAmounts(), [["@caro", ""], ["@bob", "5"], ["@alice", "2"]]);
    assert.equal(app.button("Review tips").disabled, true);
    assert.doesNotMatch(app.host.textContent, /Enter a positive whole number of sats/);
    await app.fill("X handles", "@CAROL, @Bob @alice @BOB");
    assert.deepEqual(tipAmounts(), [["@carol", "11"], ["@bob", "5"], ["@alice", "2"]]);
    assert.equal(app.button("Review tips").disabled, false);
    await app.fill("X handles", "@alice @bob");
    assert.deepEqual(tipAmounts(), [["@alice", "2"], ["@bob", "5"]]);
    await app.settle(() => handles.blur());
    await app.fill("X handles", "@alice @bob @carol");
    assert.deepEqual(tipAmounts(), [["@alice", "2"], ["@bob", "5"], ["@carol", ""]]);
    assert.equal(app.button("Review tips").disabled, true);
    assert.doesNotMatch(app.host.textContent, /Enter a positive whole number of sats/);
    await app.fill("Sats for @carol", "1.5");
    assert.match(app.host.textContent, /Enter a positive whole number of sats/);
    const carolAmount = app.host.querySelector('input[aria-label="Sats for @carol"]');
    assert.equal(carolAmount.getAttribute("aria-invalid"), "true");
    assert.equal(app.button("Review tips").disabled, true);
    for (const amount of [String(BigInt(Number.MAX_SAFE_INTEGER) + 1n), "9".repeat(400)]) {
      await app.fill("Sats for @carol", amount);
      assert.match(app.host.textContent, /The tip amount is too large/);
      assert.doesNotMatch(app.host.textContent, /Enter a positive whole number of sats|The total is too large/);
      assert.equal(carolAmount.getAttribute("aria-invalid"), "true");
      assert.equal(app.button("Review tips").disabled, true);
    }
    await app.fill("Sats for @carol", String(Number.MAX_SAFE_INTEGER));
    assert.match(app.host.textContent, /The total is too large/);
    assert.equal(carolAmount.hasAttribute("aria-invalid"), false);
    assert.equal(app.button("Review tips").disabled, true);
    await app.fill("Sats for @bob", "");
    await app.fill("Sats for @carol", "11");
    assert.doesNotMatch(app.host.textContent, /Enter a positive whole number of sats|too large/);
    assert.equal(app.button("Review tips").disabled, true);
    await app.fill("Sats for @bob", "5");
    await app.click("Review tips");
    assert.equal(sends, 2, "checking routes does not create payments");
    assert.match(app.host.textContent, /2 direct · 1 claimable/);
    assert.deepEqual([...app.host.querySelectorAll('ul[aria-label="Tip routes"] > li')]
      .map((row) => row.lastElementChild.textContent), ["2 sats · Direct", "5 sats · Direct", "11 sats · Claimable"]);
    await app.click("Send tips");
    assert.match(app.host.textContent, /Resume this list to recover their payment status/);
  } finally { await app.close(); }

  readFails = false;
  const reopened = await harness({ initiallyActive: "wallet-a", names });
  try {
    // Send to multiple recipients offers the list saved.
    await reopened.activate("wallet-a");
    await reopened.click("Send");
    await reopened.click("Send to multiple recipients");
    assert.match(reopened.host.textContent, /A tip list has not been sent yet/);
    await reopened.click("Open tip list");
    assert.match(reopened.host.textContent, /The wallet created all 3 tips/);
    assert.match(reopened.host.textContent, /Proof delivered/);
    assert.match(reopened.host.textContent, /Pending handoff delivered/);
    assert.match(reopened.host.textContent, /Waiting for @carol to claim/);
    assert.equal(reopened.button("Resume send"), undefined);
    await reopened.click("Refresh delivery");
    assert.equal(sends, 3);
    assert.equal(sent, 3);
  } finally { await reopened.close(); }
});

// X profiles (web/README.md, Tips to X handles): the profile of a handle
// tipped is kept in the wallet the tip was read for, display only, and
// Activity shows its picture with the X mark.
test("real App: a tipped handle's X profile is kept in its own wallet and pictured in Activity", async () => {
  const { activityHistory } = await import("../client/src/activity.js");
  const names = {
    resolve: async handle => ({ registered: false, handle, address: null }),
    tip: async () => {},
    refresh: async () => [], list: async () => ({ tips: [] }),
    profile: async handle => ({ state: "found", handle: "Erin_X", name: "Erin", picture: `https://names.test/profile/${handle}/picture` }),
    pictureUrl: handle => `https://names.test/profile/${handle}/picture`,
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@erin_x"); await app.click("Done");
    assert.equal(app.host.querySelector('input[aria-label="X handle"]').value, "Erin_X");
    await app.click("4");
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_profiles")), undefined, "reviewing a tip does not save a profile");
    await app.click("Slide to fund tip");
    await app.finishSendTransition();
    await act(async () => { await tick(); await tick(); });
    const kept = JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_profiles")));
    assert.deepEqual(Object.keys(kept), ["erin_x"]);
    assert.equal(kept.erin_x.name, "Erin");
    assert.equal(kept.erin_x.picture, true);

    app.wallet.getHistory = async () => activityHistory({ history: [{
      id: 0, direction: "sent", amount: 4, counterparty: "a".repeat(64), coin: "c".repeat(64), nullifier: null,
      status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000, tip: "erin_x",
    }], receipt: false, incoming: [], requests: [] });
    await app.click("Activity"); await app.emit();
    assert.match(app.host.textContent, /Tip to @erin_x/);
    const row = [...app.host.querySelectorAll("li")].find(li => /Tip to @erin_x/.test(li.textContent));
    assert.equal(row?.querySelector("img")?.getAttribute("src"), "https://names.test/profile/erin_x/picture");

    // Another wallet keeps no profile of this one's.
    await app.activate("wallet-b");
    assert.equal(app.stored.get(metadataKey("wallet-b", "glass_x_profiles")), undefined);
    assert.equal(app.metadata.getItem("glass_x_profiles"), null);
  } finally { await app.close(); }
});

// A tip's profile is kept only once the wallet made the payment: one the
// wallet reports unpaid leaves no suggestion behind.
test("real App: a tip that failed unpaid keeps no X profile", async () => {
  let attempts = 0;
  const names = {
    resolve: async handle => ({ registered: false, handle, address: null }),
    tip: async () => {
      attempts += 1;
      throw Object.assign(new Error("Insufficient balance"), { paymentOutcome: "not-made" });
    },
    refresh: async () => [], list: async () => ({ tips: [] }),
    profile: async handle => ({ state: "found", handle: "Erin_X", name: "Erin", picture: `https://names.test/profile/${handle}/picture` }),
    pictureUrl: handle => `https://names.test/profile/${handle}/picture`,
  };
  const app = await harness({ initiallyActive: "wallet-a", controlSendTransition: true, names });
  app.wallet.getBalance = async () => ({ available: 20 });
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", "@erin_x"); await app.click("Done");
    await app.click("4");
    assert.equal(attempts, 0);
    await app.click("Slide to fund tip");
    assert.equal(attempts, 1);
    await act(async () => { await tick(); await tick(); });
    if (app.pendingSendTransitions()) await app.finishSendTransition();
    await act(async () => { await tick(); await tick(); });
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_profiles")), undefined, "no payment, no profile kept");
  } finally { await app.close(); }
});

test("real App: finishing initial wallet loading preserves a typed Request draft", async () => {
  const app = await harness();
  try {
    await app.click("Request");
    await app.click("Add amount"); await app.amountKey("7");
    await app.activate("wallet-a");
    assert.equal(app.host.querySelector('textarea[aria-label="Message"]'), null);
    assert.equal(app.host.querySelector('output[aria-label="Amount"]').textContent, "7");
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
    await app.click("Home");
    assert.match(app.host.textContent, /Balance 5/);
    app.wallet.getBalance = () => new Promise(resolve => { finishBalance = resolve; });
    await app.activate("wallet-b");
    assert.doesNotMatch(app.host.textContent, /Balance 5/);
  } finally {
    finishBalance?.({ available: 0 });
    await app.close();
  }
});


test("real App: a queued payment left on Send again is not kept, and its row pays it once", async () => {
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
    assert.equal(Boolean(app.button("Slide to send")), false, "a plain opening is Send to");
    assert.ok(app.button("Onboard someone new"));
    await app.click("Activity");
    await app.click("Queued payment"); await app.click("Send again");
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
    assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "false", "Retry keeps the latest Tell edit");
    await app.click("Slide to send");
    await app.settle(() => {});
    await app.click("Activity");
    await app.click("Queued payment"); await app.click("Send again");
    await app.settle(() => {});
    assert.equal(app.button("Attach my contact card").getAttribute("aria-pressed"), "true", "Send again keeps Attach on");
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.equal(JSON.stringify(paid), JSON.stringify([
      { to: "alice-card", tell: true, attach: false }, { to: "alice-card", tell: false, attach: false }, { to: "payee", tell: false, attach: true },
    ]));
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
    assert.equal(Boolean(app.listed("alice…alice")), false, "the payment is not offered again");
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
    await app.activate("wallet-a"); await app.click("Send"); await app.payMany("alice", "bob"); await app.amountFor(0, "2");
    await app.amountFor(1, "3");
    await app.click("Slide to send 2 payments");
    await app.settle(() => {});
    await app.click("Activity");
    assert.match(app.host.textContent, /Some payments already sent/);
    assert.match(app.host.textContent, /Already sent earlier, and in Activity: the payment to alice…alice\./, "the payment already sent is named");
    await app.click("Review payments");
    assert.ok(app.listed("bob…bob"), "the unpaid payment is back in Send to review");
    assert.equal(Boolean(app.listed("alice…alice")), false, "the paid one is not offered again");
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
      await app.activate("wallet-a"); await app.click("Send");
      if (batch) await app.payMany("alice", "bob"); else await app.payTo("alice");
      if (batch) { await app.amountFor(0, "2"); await app.amountFor(1, "3"); } else await app.amountKey("2");
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      await app.click("Activity"); await app.click("Queue");
      const saved = JSON.parse(app.metadata.getItem("glass_queued"));
      assert.equal(saved.length, batch ? 2 : 1);
      await app.click("Send");
      assert.equal(Boolean(app.listed("alice…alice")), false,
        "a saved queue intent cannot also remain as an independently sendable draft");
      assert.ok(app.button("Onboard someone new"));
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
    assert.equal(Boolean(app.listed("alice…alice")), false,
      "an edited draft entry cannot stay behind as a second payment of the same intent");
    assert.ok(app.button("Onboard someone new"));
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
    assert.equal(Boolean(app.listed("alice…alice")), false, "the queued payment does not stay in the draft");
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
          assert.equal(Boolean(app.listed("alice…alice")), false,
            "even a failed durable save transfers the intent out of its source draft");
          assert.ok(app.button("Onboard someone new"));
        } else {
          await app.click("Send");
          assert.equal(Boolean(app.listed("alice…alice")), false, "Send opens afresh");
        }
        await app.payTo(replacement.address); await app.amountKey(String(replacement.amount)); await app.click("Activity");
        if (delayedSave) { app.recover(); await app.click("Retry saving"); }
        else await app.click("Queue");
        assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }],
          "the queue takes the refused intent's own terms, never a newer payment's, even one with identical terms");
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
    assert.equal(Boolean(app.listed("alice…alice")), false, "the queue is the intent's only sendable representation");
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
      assert.ok(app.button("Onboard someone new"), "Send opens afresh; the banner keeps the payment");
      await app.click("Activity"); app.metadata.setItem("glass_queued", "[]");
      await app.click("Retry queueing");
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued")).map(({ address, amount }) => ({ address, amount })), [{ address: "alice", amount: 2 }]);
    } finally { await app.close(); }
  });
}

for (const batch of [false, true]) {
  test(`real App: zeroing a refused ${batch ? "batch entry" : "payment"} rejects Queue atomically and preserves the draft`, async () => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.wallet.getBalance = async () => ({ available: 100 });
    app.wallet.pay = app.wallet.payMany = async () => { throw paymentFailure("Last payment is not in the ledger yet"); };
    try {
      await app.activate("wallet-a"); await app.click("Send");
      if (batch) await app.payMany("alice", "bob"); else await app.payTo("alice");
      if (batch) { await app.amountFor(0, "2"); await app.amountFor(1, "3"); } else await app.amountKey("2");
      await app.click(batch ? "Slide to send 2 payments" : "Slide to send");
      if (batch) await app.amountFor(1, ""); else await app.amountKey("Delete");
      await app.click("Activity"); await app.click("Queue");
      assert.match(app.host.textContent, /Choose an amount before queueing/);
      assert.deepEqual(JSON.parse(app.metadata.getItem("glass_queued") ?? "[]"), [], "Queue neither revives the previous positive amount nor partially queues valid peers");
      await app.click("Review payments");
      assert.ok(app.listed("alice…alice"));
      if (batch) assert.ok(app.listed("bob…bob"));
      if (batch) assert.equal(app.listed("bob…bob").value, "", "the edited zero remains available for correction");
      else assert.equal(Number(app.host.querySelector("[data-current-amount]").value), 0, "the edited zero remains available for correction");
      assert.equal(Boolean(app.button("Paste")), false, "rejection did not consume the source draft");
    } finally { await app.close(); }
  });
}

for (const lostReply of [false, true]) {
  test(`real App: a ${lostReply ? "recorded payment with a lost reply" : "successful payment"} stays unsendable while its saved queue removal fails`, async () => {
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
      await app.click("Slide to send");
      await app.click("Activity");
      assert.equal(paid, 1);
      await app.click("Home");
      assert.match(app.host.textContent, /Balance 15/);
      await app.click("Activity");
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

// A request made for the code and then asked of a contact instead is
// retired: left out of Activity while open, shown once a payment to it (its
// code scanned before the ask) is on its way or in.
test("real App: a retired request shows in Activity once it is answered", async () => {
  const { paid: _paid, ...asked } = { ...request("retired-request", "SCANNED", 7), address: "retired-request", retired: true };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify([asked]));
  } });
  let status = { received: 0, payments: [], pending: 0, status: "open" };
  app.wallet.requestStatusOf = (r) => (r === asked.request ? status : { received: 0, payments: [], pending: 0, status: "open" });
  try {
    await app.activate("wallet-a");
    await app.emit();
    assert.doesNotMatch(app.host.textContent, /SCANNED/, "open and unanswered, it is left out");
    status = { received: 0, payments: [], pending: "7", status: "open" };
    await app.emit();
    assert.match(app.host.textContent, /SCANNED/, "a payment on its way shows it");
    status = { received: 5, payments: [{ id: 1, amount: 5 }], pending: 0, status: "partly_paid" };
    await app.emit();
    assert.match(app.host.textContent, /₿ 5 paid/);
    assert.equal(JSON.parse(app.metadata.getItem("glass_requests"))[0].retired, true, "the mark is kept");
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


test("real App: Get coins opens the faucet from Home and Activity omits both entry points", async () => {
  const app = await harness({ faucet: { submit: async () => "new" }, lightning: { available: true }, seed({ metadata }) { metadata.activate("wallet-a"); } });
  try {
    await app.activate("wallet-a");
    await app.click("Home");
    await app.click("Get coins");
    assert.equal(app.faucetPages.length, 1);
    assert.match(app.host.textContent, /Faucet opened in a new tab/);
    await app.click("Activity");
    assert.equal(app.button("Get coins"), undefined);
    assert.equal(app.button("Withdraw"), undefined);
    assert.equal(app.faucetPages.length, 1);
    assert.deepEqual(app.faucetSubmissions, [], "opening the page does not submit a payment");
  } finally { await app.close(); }
});

test("real App faucet: Send lists no Faucet, and the faucet's own request entered there is paid and reads Faucet", async () => {
  const app = await harness({ faucet: { status: { request: "faucet-pays" } }, seed({ metadata }) { metadata.activate("wallet-a"); } });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    assert.equal(app.button("Pay Faucet"), undefined, "the faucet is not listed among the contacts");
    await app.payTo("faucet-pays");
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
    assert.equal(app.button("Remove this ask"), undefined, "an ask is never removed from Activity");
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
    assert.equal(app.button("Remove this ask"), undefined);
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

// A welcome the faucet says it still has queued may be held to be paid in a
// batch, so one asked minutes ago still reads Queued and says how long it
// can take. One the faucet has lost, or cannot say of, and a sign-in's
// claim, which is not asked about, read No payment yet after three minutes.
test("real App faucet: a welcome the faucet holds says it can take up to about 15 minutes; others stall after three", async () => {
  const created = new Date(Date.now() - 5 * 60_000).toISOString();
  const welcome = (attempt) => ({ ...request("faucet-wallet-a", "", 5), provider: null, attempt });
  for (const [row, status, state, note] of [
    [welcome("held-welcome"), async () => ({ payment_coins: [], queued: true }), /Queued/, /Welcomes are paid in batches and can take up to about 15 minutes\. Retry if it does not arrive/],
    [welcome("lost-welcome"), async () => ({ payment_coins: [], queued: false }), /No payment yet/, /The payment hasn't arrived yet/],
    [welcome("unchecked-welcome"), null, /No payment yet/, /The payment hasn't arrived yet/],
    [{ ...request("faucet-wallet-a", "", 100), provider: "github", claim: true, attempt: "late-claim" }, null, /No payment yet/, /The payment hasn't arrived yet/],
  ]) {
    // A welcome not held is asked again by itself at once; the faucet still
    // has it, unpaid, so it stays queued (marked `auto`).
    const app = await harness({ faucet: { status, submit: async () => ({ payment_status: "pending", payment_coins: [] }) }, seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_requests", JSON.stringify([{ ...row, faucet: true, state: "queued", before: [], created }]));
    } });
    try {
      await app.activate("wallet-a");
      await app.expand("Asked Faucet");
      assert.match(app.host.textContent, state, row.attempt);
      assert.match(app.host.textContent, note, row.attempt);
      if (state.source === "Queued") assert.doesNotMatch(app.host.textContent, /No payment yet|arrived yet/);
      assert.ok(app.button("Retry"), row.attempt);
    } finally { await app.close(); }
  }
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
    assert.ok(app.button("Retry"), "opening Faucet leaves the wallet on Activity");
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
    await app.click("Send");
    assert.equal(app.button("Pay Faucet"), undefined, "the faucet is not listed among the contacts");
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

// The faucet page's own claim is paid to a request made for it alone: its
// address is labelled the Faucet's before the page has it, so the payment
// reads as the Faucet's, as an ask's does.
test("real App faucet: the faucet page's own claim reads as from Faucet", async () => {
  const app = await harness({ faucet: {}, seed({ metadata }) { metadata.activate("wallet-a"); } });
  try {
    await app.activate("wallet-a");
    await app.click("Home");
    await app.click("Get coins");
    let destination;
    await act(async () => { destination = await app.faucetPage().onDestination("direct"); await tick(); });
    assert.equal(JSON.parse(app.metadata.getItem("glass_payees"))[destination], "faucet");
    app.wallet.getHistory = async () => ({
      transfers: [{ id: "claim", coin: "cd".repeat(32), direction: "INCOMING", counterparty: destination,
        status: "PRECONFIRMED", amount: 800, created: "2026-11-15T00:00:00.000Z" }],
      requested: [], contacts: [], introductions: [], publicationFailure: null,
    });
    await app.emit();
    assert.match(app.host.textContent, /Preconfirmed from Faucet/);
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

test("real App: the Faucet is not listed as a contact", async () => {
  const app = await harness({ initiallyActive: "wallet-a", faucet: {} });
  try {
    await contactsMode(app);
    assert.equal(app.button("Faucet"), undefined);
    assert.match(app.host.textContent, /No contacts yet/, "with no contacts the list is empty");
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
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'), "Request opens on the pad for Alice");
    assert.equal(app.host.querySelector('output[aria-label="From"]').textContent, "Alice");
    await app.amountKey("5"); await app.click("Done"); await app.click("Ask Alice");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "sendRequest").args), '[1,5,""]');
    await app.click("Activity"); await app.click("Contacts");
    assert.equal(app.button("Faucet"), undefined, "the faucet is not among the contacts");
  } finally { await app.close(); }
});

test("real App: the bottom bar opens Contacts and Settings directly", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    const nav = app.host.querySelector("nav");
    assert.ok(nav.contains(app.button("Contacts")));
    assert.ok(nav.contains(app.button("Settings")));
    await app.click("Contacts");
    const actions = [...app.host.querySelectorAll("header button")];
    assert.deepEqual(actions.map(button => button.getAttribute("aria-label")), ["Add contact"], "Add contact is the header's icon action");
    assert.equal(actions[0].textContent, "", "an icon, named by its label");
    assert.equal(app.host.querySelectorAll('button[aria-label="Add contact"]').length, 1, "and the only one");
    const labels = () => [...app.host.querySelectorAll("h2")].map(h => h.textContent);
    assert.deepEqual(labels(), [], "no contacts: no Your contacts label, and the card has none");
    const you = app.host.querySelector('section[aria-label="You"]');
    assert.deepEqual([...you.querySelectorAll("button")].map(button => button.getAttribute("aria-label")), ["Share my contact"], "a network without X tips: the card alone");
    assert.match(you.textContent, /Your contact card/);
    assert.match(you.textContent, /Others add you as a contact with it/, "no X tips: the card's own subtitle");
    assert.equal(app.host.querySelector(".wallet-x-recipient-mark"), null, "a network without X has no starter handles");
    await app.click("Settings");
    assert.ok(app.button("Hold for backup"));
    assert.match(app.host.textContent, /Courier/);
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, /Courier/);
  } finally { await app.close(); }
});

test("real App: a wallet's saved X contacts start as the four starters, in Contacts and both Send recipient lists", async () => {
  const handles = ["therealyingtong", "robin_linus", "liameagen", "lucidLuckyLee"];
  const calls = [];
  const names = {
    batchAvailable: true,
    resolve: async (handle) => {
      calls.push(["resolve", handle]);
      return { handle, registered: false, address: null };
    },
    profile: async (handle) => ({ state: "found", handle: handles.find((shown) => shown.toLowerCase() === handle) }),
    tip: async (...args) => { calls.push(["tip", ...args]); },
    loadTipBatch: async () => ({ draft: null }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.book.contacts = [alice];
  const starterRows = () => [...app.host.querySelectorAll('button[aria-label^="Tip @"]')];
  const xRows = () => [...app.host.querySelectorAll('button[aria-label^="@"]')];
  try {
    await app.activate("wallet-a");
    await app.click("Contacts");
    assert.ok(app.button("Alice"));
    assert.deepEqual([...app.host.querySelectorAll("h2")].map(h => h.textContent), ["Your contacts"], "the card, then the labelled contacts");
    assert.ok(app.button("Alice").querySelector('[aria-hidden="true"].rounded-full'), "a contact's row starts with its face");
    assert.deepEqual(xRows().map((button) => button.getAttribute("aria-label")), handles.map((handle) => `@${handle}`));
    for (const [index, button] of xRows().entries()) {
      assert.equal(button.textContent, `@${handles[index]}`, "the handle alone: no profile known, no line under it");
      assert.equal(button.firstElementChild, button.querySelector(".wallet-x-recipient-mark"), "the X mark leads the row");
    }
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), undefined, "the starters are listed, nothing saved");
    assert.deepEqual(calls, [], "displaying starter handles does not resolve them");
    await app.click("@liameagen");
    const actions = app.host.querySelector('[role="group"][aria-label="Contact actions"]');
    assert.deepEqual([...actions.querySelectorAll("button")].map((b) => b.getAttribute("aria-label")), ["Tip @liameagen on X", "Remove @liameagen"], "a tap opens its actions");
    assert.deepEqual(calls, [], "opening them resolves nothing");
    await app.click("Tip @liameagen on X");
    assert.equal(app.host.querySelector('input[aria-label="X handle"]')?.value, "liameagen");
    assert.ok(app.host.querySelector('[aria-label="Number pad"]'));
    assert.equal(app.host.querySelector('output[aria-label="Amount"]')?.value, "0");
    assert.deepEqual(calls, [["resolve", "liameagen"]]);
    await app.click("Close Send");
    const sorted = [...handles].sort((a, b) => a.localeCompare(b, undefined, { sensitivity: "base" }));
    assert.deepEqual(starterRows().map((button) => button.getAttribute("aria-label")), sorted.map((handle) => `Tip @${handle} on X`));
    const shortcuts = app.host.querySelectorAll('[aria-label="Onboard and recent recipients"] button');
    assert.deepEqual([...shortcuts].map((button) => button.getAttribute("aria-label")), ["Onboard someone new"]);
    await app.click("Send to multiple recipients");
    const batchRows = [...app.host.querySelectorAll('button[aria-label^="Choose @"]')];
    assert.deepEqual(batchRows.map((button) => button.getAttribute("aria-label")), sorted.map((handle) => `Choose @${handle}`));
    assert.ok(batchRows.every((button) => button.querySelector(".wallet-x-recipient-mark")));
    await app.click("Choose @lucidLuckyLee");
    assert.ok(app.button("Remove @lucidLuckyLee"));
    assert.deepEqual(calls, [["resolve", "liameagen"]], "choosing a chip does not resolve or pay it");
    assert.deepEqual(app.book.contacts, [alice]);
    assert.deepEqual(app.contactCalls, []);
  } finally { await app.close(); }
});

// Saved X contacts (web/README.md, Saved X contacts): Remove asks a second
// tap, then takes the handle from Contacts and both Send lists, in the
// wallet shown only.
test("real App: a saved X contact is removed on a second tap, from Contacts and both Send lists, in its own wallet", async () => {
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    loadTipBatch: async () => ({ draft: null }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  const xRows = () => [...app.host.querySelectorAll('button[aria-label^="@"]')].map((b) => b.getAttribute("aria-label"));
  try {
    await app.activate("wallet-a");
    await app.click("Contacts");
    await app.click("@robin_linus");
    await app.click("Remove @robin_linus");
    assert.ok(app.button("Remove @robin_linus?"), "the first tap asks again");
    assert.ok(xRows().includes("@robin_linus"), "and removes nothing");
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), undefined);
    await app.click("Remove @robin_linus?");
    await act(async () => { await tick(); await tick(); });
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts, [{ handle: "therealyingtong" }, { handle: "liameagen" }, { handle: "lucidLuckyLee" }], "saved in the wallet's metadata, cases kept");
    assert.deepEqual(xRows(), ["@therealyingtong", "@liameagen", "@lucidLuckyLee"]);
    await app.click("Send");
    assert.equal(app.button("Tip @robin_linus on X"), undefined, "gone from Send to");
    assert.ok(app.button("Tip @liameagen on X"));
    await app.click("Send to multiple recipients");
    assert.equal(app.button("Choose @robin_linus"), undefined, "and from Send to multiple recipients");
    assert.ok(app.button("Choose @liameagen"));
    // Another wallet keeps its own list: still the four.
    await app.activate("wallet-b");
    await app.click("Contacts");
    assert.deepEqual(xRows(), ["@therealyingtong", "@robin_linus", "@liameagen", "@lucidLuckyLee"]);
    assert.equal(app.stored.get(metadataKey("wallet-b", "glass_x_contacts")), undefined);
  } finally { await app.close(); }
});

// A saved X contact the wallet tipped, once removed, stays out of both Send
// lists though its payment history names it; it can still be typed, and
// adding it back clears its removal (web/README.md, Saved X contacts).
test("real App: a removed X contact the wallet tipped stays out of both Send lists until added back", async () => {
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    profile: async (handle) => ({ state: "found", handle, name: "" }),
    loadTipBatch: async () => ({ draft: null }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_contacts", JSON.stringify({ contacts: [{ handle: "dave" }, { handle: "liameagen" }], removed: [], list: null }));
    metadata.setItem("glass_x_profiles", JSON.stringify({ dave: { handle: "dave", name: "", picture: false, at: 1 } }));
  } });
  const marks = () => { const { removed, list } = JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))); return { removed, list }; };
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    assert.ok(app.button("Tip @dave on X"));
    await app.click("Contacts");
    await app.click("@dave");
    await app.click("Remove @dave");
    await app.click("Remove @dave?");
    await act(async () => { await tick(); await tick(); });
    assert.deepEqual(marks(), { removed: ["dave"], list: null }, "kept as removed");
    await app.click("Send");
    assert.equal(app.button("Tip @dave on X"), undefined, "the tip history does not bring it back to Send to");
    await app.click("Send to multiple recipients");
    assert.equal(app.button("Choose @dave"), undefined, "nor to the Contacts tab");
    assert.ok(app.button("Choose @liameagen"));
    await app.fill("Contact or X @handle", "@dave");
    assert.ok(app.button("Choose @dave"), "typed, it can still be chosen");
    await app.click("Contacts");
    await addContactByPaste(app);
    await app.fill("Their contact card", "@dave"); await act(async () => { await tick(); await tick(); });
    await app.click("Add"); await act(async () => { await tick(); await tick(); });
    assert.deepEqual(marks(), { removed: [], list: null }, "added back, no longer removed");
    await app.click("Send");
    assert.ok(app.button("Tip @dave on X"));
  } finally { await app.close(); }
});

// A removal whose write fails changes nothing (web/README.md, Saved X
// contacts): the list and its removals are one value, so the handle is
// neither gone from the list nor kept as removed.
test("real App: a saved X contact whose removal cannot be written stays saved and not removed", async () => {
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    loadTipBatch: async () => ({ draft: null }),
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const kept = JSON.stringify({ contacts: [{ handle: "dave" }, { handle: "liameagen" }], removed: [], list: null });
  const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_contacts", kept);
    metadata.setItem("glass_x_profiles", JSON.stringify({ dave: { handle: "dave", name: "", picture: false, at: 1 } }));
  } });
  try {
    await app.activate("wallet-a");
    await app.click("Contacts");
    app.blockXContactWrites();
    await app.click("@dave");
    await app.click("Remove @dave");
    await app.click("Remove @dave?");
    await act(async () => { await tick(); await tick(); });
    assert.match(app.host.textContent, /Storage write blocked/, "the failure is reported");
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), kept, "neither the list nor its removals changed");
    assert.ok(app.button("@dave"), "still listed");
    app.recover();
    await app.click("Send");
    assert.ok(app.button("Tip @dave on X"), "and still in Send to");
  } finally { await app.close(); }
});

// Add contact takes an X handle (web/README.md, Adding a contact): `@handle`,
// an X profile link or a tip link, looked up on X, refused when X has no
// such account or it is saved already; a card is added as before.
test("real App: Add contact saves an X handle, refuses a missing or saved one, and adds a card as before", async () => {
  const lookups = [];
  const names = {
    resolve: async (handle) => ({ handle, registered: false, address: null }),
    profile: async (handle) => {
      lookups.push(handle);
      if (handle === "ghost") return { state: "missing", handle };
      if (handle === "dana") return { state: "unavailable", handle };
      return { state: "found", handle: handle === "erin_x" ? "Erin_X" : handle, name: handle === "erin_x" ? "Erin Example" : "" };
    },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  const field = () => app.host.querySelector('textarea[aria-label="Their contact card"]');
  const settle = () => act(async () => { await tick(); await tick(); });
  const xRows = () => [...app.host.querySelectorAll('button[aria-label^="@"]')];
  try {
    await app.activate("wallet-a");
    await app.click("Contacts");
    await addContactByPaste(app);
    const caption = (id) => app.host.querySelector(`label[for="${id}"]`)?.textContent;
    assert.equal(caption(field().id), "Contact card or X @handle");
    assert.equal(field().getAttribute("placeholder"), "Paste here");
    const nameId = app.host.querySelector('input[aria-label="Name"]').id;
    assert.equal(caption(nameId), "Name");
    await app.fill("Their contact card", "@ghost"); await settle();
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "a handle asks no name");
    assert.equal(caption(nameId), undefined, "and its caption goes with it");
    assert.match(app.host.textContent, /No X account called @ghost/);
    assert.equal(app.button("Add").disabled, true);
    await app.fill("Their contact card", "@Robin_Linus"); await settle();
    assert.match(app.host.textContent, /@Robin_Linus is already in your contacts/);
    assert.equal(app.button("Add").disabled, true);
    await app.fill("Their contact card", "https://x.com/erin_x"); await settle();
    const preview = app.host.querySelector('[role="group"][aria-label="X account @Erin_X"]');
    assert.ok(preview, "who the handle is, in X's case");
    assert.match(preview.textContent, /Erin Example · on X/);
    await app.click("Add"); await settle();
    assert.equal(field(), null, "back to the contact list");
    assert.doesNotMatch(app.host.textContent, /already in your contacts/, "the handle just added is not refused as it leaves");
    const erin = xRows().find((b) => b.getAttribute("aria-label") === "@Erin_X");
    assert.ok(erin, "listed");
    assert.match(erin.textContent, /Erin Example/, "with its display name");
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts.at(-1), { handle: "Erin_X", name: "Erin Example" });
    // A tip link, whose profile cannot be read: added without a name.
    await addContactByPaste(app);
    await app.fill("Their contact card", "https://wallet.test/#tip=@Dana"); await settle();
    assert.match(app.host.querySelector('[role="group"][aria-label="X account @Dana"]').textContent, /on X/);
    await app.click("Add"); await settle();
    assert.equal(xRows().find((b) => b.getAttribute("aria-label") === "@Dana")?.textContent, "@Dana");
    assert.deepEqual(lookups, ["ghost", "erin_x", "dana"], "a saved handle is not looked up");
    // A card keeps today's flow: a name, then the wallet's contact.
    await addContactByPaste(app);
    await app.fill("Their contact card", "web+scsv:tscsv1bobscard");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'));
    await app.fill("Name", "Bob");
    await app.click("Add");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "add").args), '["Bob","tscsv1bobscard"]');
    assert.equal(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts.length, 6, "a card saves no handle");
  } finally { await app.close(); }
});

// Without X tips Add contact reads no handle (web/README.md, Adding a contact).
test("real App: without X tips Add contact takes no handle", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.parseRequest = async () => { throw new Error("malformed payment request"); };
  try {
    await contactsMode(app);
    await addContactByPaste(app);
    const card = app.host.querySelector('textarea[aria-label="Their contact card"]');
    assert.equal(app.host.querySelector(`label[for="${card.id}"]`).textContent, "Contact card");
    await app.fill("Name", "Erin"); await app.fill("Their contact card", "@erin");
    await app.click("Add");
    assert.match(app.host.textContent, /Not a contact card/);
  } finally { await app.close(); }
});

// A tip's outcome offers to save its handle, under the tip's row in
// Activity (web/README.md, Saved X contacts): only for one not saved, in
// the wallet that sent it, and nothing is saved without the tap. A save
// that fails says why in the same place, with Retry.
test("real App: a tip to a handle not saved offers Save @handle to contacts under its row, in the wallet that sent it", async () => {
  const tipped = [];
  const names = {
    resolve: async handle => ({ registered: true, handle, address: "b".repeat(64) }),
    tip: async (handle, amount) => { tipRecord(tipped, handle, amount); },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const tip = async (app, handle) => {
    await app.click("Send");
    await app.chooseSendOption("Scan"); await app.click("Enter payment request"); await app.fill("Request or @handle", `@${handle}`); await app.click("Done");
    await app.amountKey("2");
    await app.click("Slide to fund tip");
    await app.click("Activity"); await app.emit();
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  withTips(app, tipped);
  try {
    await app.activate("wallet-a"); await app.emit();
    await tip(app, "robin_linus");
    assert.doesNotMatch(app.host.textContent, /to contacts/, "a saved handle is not offered");
    await tip(app, "dave");
    assert.match(tipSaveRow(app, "dave")?.textContent ?? "", /Tip to @dave/, "offered under the tip's row");
    assert.ok(!tipSaveRow(app, "dave").querySelector('[aria-expanded="true"]'), "with the row closed");
    assert.ok([...app.host.querySelectorAll("button")].filter((b) => b.textContent === "Save @dave to contacts").every((b) => b.closest("li")), "and nowhere else");
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), undefined, "nothing saved without the tap");
    await app.activate("wallet-b"); await app.emit();
    await app.click("Activity");
    assert.equal(app.button("Save @dave to contacts"), undefined, "another wallet is not offered it");
    await app.activate("wallet-a"); await app.emit();
    await tip(app, "dave");
    assert.equal(app.host.querySelectorAll('[role="group"][aria-label="Save @dave to contacts"]').length, 1, "under the newest tip to it alone");
    assert.equal(tipSaveRow(app, "dave"), [...app.host.querySelectorAll("li")].find((li) => /Tip to @dave/.test(li.textContent)));
    app.blockXContactWrites();
    await app.click("Save @dave to contacts");
    await act(async () => { await tick(); await tick(); });
    const alert = tipSaveLine(app, "dave")?.querySelector('[role="alert"]');
    assert.match(alert?.textContent ?? "", /Could not save @dave to contacts\. .*Storage write blocked/, "a failed save says why under the row");
    assert.equal(app.stored.get(metadataKey("wallet-a", "glass_x_contacts")), undefined);
    app.recover();
    await app.click([...tipSaveLine(app, "dave").querySelectorAll("button")].find((b) => b.textContent === "Retry"));
    await act(async () => { await tick(); await tick(); });
    assert.equal(app.button("Save @dave to contacts"), undefined, "gone once saved");
    assert.deepEqual(JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_contacts"))).contacts.at(-1), { handle: "dave" });
    assert.equal(app.stored.get(metadataKey("wallet-b", "glass_x_contacts")), undefined);
    await app.click("Contacts");
    assert.ok(app.button("@dave"), "listed in Contacts");
    // Removed again, the tip that offered it offers it no more.
    await app.click("@dave");
    await app.click("Remove @dave");
    await app.click("Remove @dave?");
    await act(async () => { await tick(); await tick(); });
    assert.equal(app.button("@dave"), undefined);
    await app.click("Activity");
    assert.equal(app.button("Save @dave to contacts"), undefined, "saved then removed: not offered again");
  } finally { await app.close(); }
});

test("real App: My contact shows the wallet's public card, and a new card needs a second tap", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Contacts");
    await app.click("Share my contact");
    const dialog = app.host.querySelector('[role="dialog"][aria-label="My contact"]');
    assert.equal(dialog.querySelector("h1").textContent, "My contact");
    const instructions = document.getElementById(dialog.getAttribute("aria-describedby"));
    assert.equal(instructions.textContent.trim(), "Share this card so someone can add you and send or request payments.");
    await app.click(instructions);
    assert.ok(app.host.contains(dialog), "the instructions stay visible when tapped");
    assert.ok(app.button("Add contact"), "Contacts stays mounted behind it");
    assert.ok(app.button("Copy"), "the card's Copy is under its code");
    await app.click("Copy");
    assert.match(app.copied.at(-1), /^https:\/\/wallet\.test\/#contact=\S+$/, "Copy gives the card's link to this app");
    assert.equal(JSON.stringify(app.contactCalls.map(c => c.name)), '["publicCard"]');
    await app.click("Close my contact");
    assert.ok(!app.host.querySelector('[role="dialog"]'), "Escape closes it");
    assert.ok(app.button("Add contact"), "returns to Contacts");
    await app.click("Share my contact");
    await app.click("New card");
    assert.equal(app.contactCalls.some(c => c.name === "rotatePublicCard"), false, "replacing a card the world holds asks first");
    assert.ok(app.host.textContent.includes("Share the new QR with anyone who wants to add you. Your existing contacts stay connected."));
    await app.click("Tap again to replace");
    assert.equal(app.contactCalls.filter(c => c.name === "rotatePublicCard").length, 1);
    assert.ok(app.host.querySelector('[role="dialog"]'), "its buttons leave it open");
    await app.settle(() => app.host.querySelector('[role="dialog"]').click());
    assert.ok(!app.host.querySelector('[role="dialog"]'), "a tap outside the code and its buttons closes it");
    assert.ok(app.button("Add contact"));
  } finally { await app.close(); }
});

test("real App: a link's payload leaves the address bar on a path that starts with two slashes", async () => {
  window.history.replaceState({ kept: true }, "", "https://wallet.test//index.html?contact=tscsv1bobscard");
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false });
  try {
    assert.equal(window.location.href, "https://wallet.test//index.html", "the payload is gone and the page stays where it was");
    assert.equal(window.history.state?.kept, true, "the entry keeps its state");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: a contact card's link opens Contacts with its card in Add contact", async () => {
  window.history.replaceState(null, "", "/#contact=tscsv1bobscard");
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false });
  try {
    assert.equal(window.location.hash, "", "the link is taken out of the address bar as the page loads");
    await app.activate("wallet-a");
    assert.equal(app.host.querySelector('textarea[aria-label="Their contact card"]')?.value, "tscsv1bobscard");
    assert.ok(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Paste"]').checked, "a card's link opens on Paste, not Scan");
    assert.equal(document.activeElement, app.host.querySelector('input[aria-label="Name"]'), "on Paste, the name field is focused");
    await app.fill("Name", "Bob");
    await app.click("Add");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "add").args), '["Bob","tscsv1bobscard"]');
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The browser's back (screen-history.js), with a link the page opened at:
// the link leaves the address bar as before, and the screen it opens is a
// step in the history, marked in the entry's state only.
test("real App: a contact card's link opens Add contact as a step the browser's back closes, and forward opens nothing", async () => {
  window.history.replaceState(null, "", "/#contact=tscsv1bobscard");
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false, browser: true });
  const form = () => app.host.querySelector('textarea[aria-label="Their contact card"]');
  try {
    assert.equal(window.location.hash, "", "the link is taken out of the address bar as the page loads");
    await app.activate("wallet-a");
    await app.travel();
    assert.equal(form()?.value, "tscsv1bobscard");
    assert.equal(window.history.state?.glassScreen?.depth, 2, "the Contacts tab is a step in the history, and Add contact one more");
    assert.equal(window.location.href, "https://wallet.test/", "at the address the page shows");
    await app.browserBack();
    assert.equal(form(), null, "back closes Add contact, as its × does");
    assert.ok(app.button("Add contact"), "on the contact list");
    assert.equal(window.location.hash, "", "the link stays out of the address bar");
    await app.browserForward();
    assert.equal(form(), null, "forward opens nothing");
    assert.equal(app.screens().depth, 1);
    // The frame's × takes its step off the history too.
    await app.click("Add contact");
    await app.travel();
    assert.equal(window.history.state?.glassScreen?.depth, 2);
    await app.click("Close contact details");
    await app.travel();
    assert.equal(window.history.state?.glassScreen?.depth, 1, "back on the Contacts tab's entry");
    assert.equal(form(), null);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Contacts' header opens Add contact on Scan: a test that pastes a card
// switches the form to Paste first, as a user would.
async function addContactByPaste(app) {
  await app.click("Add contact");
  await app.click(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Paste"]'));
}

// On Scan a phone's keyboard would cover the camera: Contacts' header opens
// Add contact without focusing the name, and turning to Paste focuses it.
test("real App: Add contact focuses its name on Paste, not on Scan", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const name = () => app.host.querySelector('input[aria-label="Name"]');
  try {
    await contactsMode(app);
    await app.click("Add contact");
    assert.ok(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Scan"]').checked);
    assert.notEqual(document.activeElement, name(), "on Scan the name is not focused");
    await app.click(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Paste"]'));
    assert.equal(document.activeElement, name(), "turning to Paste focuses it");
  } finally { await app.close(); }
});

// Add contact titles itself in the frame's header, and captions each field:
// Name on both tabs (over the camera on Scan), Contact card on Paste only.
test("real App: Add contact shows its title and a caption over each field", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const caption = (field) => field && app.host.querySelector(`label[for="${field.id}"]`)?.textContent;
  const name = () => app.host.querySelector('input[aria-label="Name"]');
  const card = () => app.host.querySelector('textarea[aria-label="Their contact card"]');
  try {
    await contactsMode(app);
    await app.click("Add contact");
    assert.deepEqual([...app.host.querySelectorAll("h1")].map((h) => h.textContent), ["Add contact"], "the frame's title");
    assert.equal(caption(name()), "Name", "Name is captioned on Scan");
    assert.equal(name().placeholder, "", "the caption names the field, not a placeholder");
    assert.equal(card(), null, "Scan has no card field");
    await app.click(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Paste"]'));
    assert.deepEqual([...app.host.querySelectorAll("h1")].map((h) => h.textContent), ["Add contact"]);
    assert.equal(caption(name()), "Name", "and on Paste");
    assert.equal(caption(card()), "Contact card");
    assert.equal(card().placeholder, "Paste here");
  } finally { await app.close(); }
});

test("real App: Add contact and Send each request the camera on first entry and wait for a tap afterward", async () => {
  const requests = [];
  const app = await harness({
    initiallyActive: "wallet-a",
    getUserMedia: async ({ video, audio }) => {
      assert.equal(audio, false);
      requests.push(video?.facingMode?.ideal ?? video);
      const name = requests.length === 1 ? "NotFoundError" : "NotAllowedError";
      throw Object.assign(new Error("Camera unavailable"), { name });
    },
  });
  try {
    await contactsMode(app);
    await app.click("Add contact");
    const scan = app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Scan"]');
    assert.ok(scan.checked, "Contacts' header opens Add contact on Scan");
    assert.deepEqual(requests, ["environment", true], "the first entry asks at once; a missing preferred camera retries once without constraints");
    await app.fill("Name", "Bob");
    assert.ok(scan.checked, "the form stays on its Scan tab");
    assert.equal(app.host.querySelector('input[aria-label="Name"]').value, "Bob");
    assert.match(app.host.querySelector('[aria-label="QR scanner"] [role="alert"]').textContent, /site's browser settings/i);
    await app.click("Dismiss");
    assert.ok(app.button("Click to scan"));
    await app.click(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Paste"]'));
    await app.click(scan);
    assert.ok(app.button("Click to scan"));
    assert.deepEqual(requests, ["environment", true], "returning to Add contact's scanner does not ask again");
    await app.click("Close contact details");
    await app.click("Add contact");
    assert.ok(app.host.querySelector('[aria-label="Contact card input"] input[aria-label="Scan"]').checked, "a later opening is on Scan too");
    assert.ok(app.button("Click to scan"));
    assert.deepEqual(requests, ["environment", true], "and waits for a tap");
    await app.click("Close contact details");
    await app.click("Home");
    await app.click("Send");
    await app.click("Scan");
    assert.deepEqual(requests, ["environment", true, "environment"], "Send makes its own initial request without retrying a denial");
    assert.ok(app.button("Try again"));
    await app.click("Close Send");
    await app.click("Scan");
    assert.ok(app.button("Click to scan"));
    assert.equal(requests.length, 3, "returning to Send's scanner does not ask again");
    await app.click("Click to scan");
    assert.deepEqual(requests, ["environment", true, "environment", "environment"], "an explicit retry is a single attempt");
    assert.ok(app.button("Try again"));
  } finally { await app.close(); }
});

test("real App: a contact is added from a card and a name, and sends nothing", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await contactsMode(app);
    await addContactByPaste(app);
    await app.fill("Their contact card", "https://other.test/#contact=tscsv1carolscard");
    assert.equal(app.host.querySelector('textarea[aria-label="Their contact card"]').value, "tscsv1carolscard", "a card's link reads as its card");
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
    await addContactByPaste(app);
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
    await addContactByPaste(app);
    await app.fill("Their contact card", "tscsv1alicesanyamountrequestnomessage00000000");
    await app.fill("Name", "Alice");
    await app.click("Add");
    assert.match(app.host.textContent, /That is a payment request, not a contact card/);
    assert.equal(app.contactCalls.some(c => c.name === "add"), false, "no contact whose requests would never arrive");
  } finally { await app.close(); }
});

test("real App: Send to lists no contact requests and offers no Add contact; Contacts does both", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  app.book.introductions = [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [] }];
  const listed = () => [...app.host.querySelectorAll('[role="group"]')].some(g => g.getAttribute("aria-label")?.startsWith("Contact request from"));
  try {
    await contactsMode(app);
    assert.ok(listed(), "Contacts lists the contact request");
    assert.ok(app.button("Add contact"));
    assert.match(app.host.textContent, /courier\.test/, "Contacts gives each contact a second line");
    await app.click("Send");
    assert.ok(app.button("Pay Alice"));
    assert.equal(listed(), false, "Send to lists contacts only");
    assert.equal(app.button("Add contact"), undefined, "and offers no Add contact");
    assert.doesNotMatch(app.host.textContent, /courier\.test/, "and names them alone");
  } finally { await app.close(); }
});

test("real App: an introduction is accepted under a name or dismissed", async () => {
  for (const accept of [true, false]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.introductions = [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [] }];
    try {
      await contactsMode(app);
      const listed = () => [...app.host.querySelectorAll('[role="group"]')].some(g => g.getAttribute("aria-label")?.startsWith("Contact request from"));
      assert.ok(listed(), "the introduction is listed, with its answers in its row");
      if (accept) {
        // The row's Accept opens the form that names the contact.
        await app.click("Accept");
        await app.click("Accept");
        assert.match(app.host.textContent, /Give the contact a name/);
        await app.fill("Name", "Dana"); await app.click("Accept");
        assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "acceptIntroduction").args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e","Dana"]');
        assert.ok(app.button("Dana"), "the accepted contact joins the list");
      } else {
        await app.click("Dismiss");
        assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "dismissIntroduction").args), '["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e",[]]', "a bare introduction is dismissed by its empty set");
        assert.equal(listed(), false);
      }
    } finally { await app.close(); }
  }
});

test("real App: a request an introduction carried is Activity's: paid as is or added and paid, through Send, or only added", async () => {
  const introduction = () => [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [{ request: "tscsv1asking", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c", mailbox: "asking-mailbox", amount: 5, memo: "lunch", timestamp: 1_800_000_000 }] }];
  for (const way of ["pay", "add and pay", "add"]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.introductions = introduction();
    askingParsed(app);
    // As the wallet decides: a card that is no contact's names nobody to
    // tell; a contact whose acceptance it has not heard confirmed neither,
    // and takes no card.
    if (way === "add and pay") app.wallet.contactBook.recipient = async () => ({ payee: { contact: 1, name: "Dana" }, attribution: null, attachable: false });
    const paid = [];
    app.wallet.pay = async (to, amount, options = {}) => { paid.push({ to, amount, tell: !!options.tellSender, attach: options.attachCard, open: options.requireUnpaid === true, listed: options.reviewed.listed }); };
    try {
      await contactsMode(app);
      assert.doesNotMatch(app.host.textContent, /Someone/, "not among the contacts");
      await app.click("Activity");
      assert.match(app.host.textContent, /Payment request/);
      assert.match(app.host.textContent, /lunch/);
      await app.expand("Payment request");
      assert.equal(app.host.querySelector('[role="slider"], [aria-label^="Slide to"]'), null, "no slide on the row");
      if (way === "pay") {
        await app.click("Pay this request");
        assert.equal(app.contactCalls.some(c => c.name === "acceptIntroduction"), false, "paid without becoming a contact");
      } else {
        await app.click("Add them as a contact");
        await app.fill("Name", "Dana");
        assert.equal(app.host.querySelector('form [aria-label^="Slide to"]'), null, "no slide in the form");
        await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === (way === "add" ? "Add contact" : "Add and pay")));
        assert.equal(JSON.stringify(app.contactCalls.filter(c => c.name === "acceptIntroduction").map(c => c.args)), '[["7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e","Dana"]]', "accepted once");
      }
      await app.settle(() => {});
      if (way !== "add") {
        assert.equal(app.host.querySelector("h1")?.textContent, "Send", "Pay opens Send");
        assert.match(app.host.textContent, /Total₿ 5/, "with the request's amount");
        assert.equal(app.host.querySelector('button[aria-label^="Tell "]'), null, "with nobody to tell");
        if (way === "add and pay") assert.equal(app.button("Attach my contact card"), undefined, "and no card for a contact");
        assert.equal(paid.length, 0, "nothing paid before Send's slide");
        await app.click("Slide to send");
        await app.settle(() => {});
      } else assert.notEqual(app.host.querySelector("h1")?.textContent, "Send");
      // Anonymous, also when added: the wallet tells a new contact nothing
      // until it confirms the acceptance.
      const listed = way === "pay" ? { introduced: { card: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c" } }
        : { received: { contact: 1, hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c" } };
      assert.deepEqual(paid, way === "add" ? [] : [{ to: "tscsv1asking", amount: 5, tell: false, attach: false, open: true, listed }]);
    } finally { await app.close(); }
  }
});

// Whether the amount column of the history row that shows `text` is hidden
// (a request's keeps it, its buttons on a line of their own).
const amountHidden = (app, text) => [...app.host.querySelectorAll("button[aria-expanded]")].find(b => b.textContent.includes(text))
  .querySelector(".shrink-0.text-right > div").className.split(" ").includes("invisible");
const introducedBy = (requests) => [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests }];
const asking = (extra = {}) => ({ request: "tscsv1asking", hash: "693e80aa50c719ea0ca78f2e7f1e2614b611072e5ea6e1cb167727e1482c535c", mailbox: "asking-mailbox", amount: 5, memo: "lunch", timestamp: 1_800_000_000, paid: false, settled: false, ...extra });
// The request `asking` carries, as the wallet parses it: its amount for
// Send to fill (`amount`), and no contact card.
const askingParsed = (app, amount = 5) => {
  const parse = app.wallet.parseRequest;
  app.wallet.parseRequest = async request => request === "tscsv1asking" ? { address: request, mailbox: "asking-mailbox", courier: "https://courier.test", card: false, amount } : parse(request);
};

test("real App: introduced requests are keyed by who sent them, and a time out of range does not stop Activity", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const far = 1e20;
  app.book.introductions = [
    { card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: far, requests: [asking({ timestamp: far })] },
    { card: "tscsv1other", mailbox: "fa8eb302a0ed78280a270d5b6f8ebc22f278a4898ed6b7e162bb5820722259f0", timestamp: far, requests: [asking({ timestamp: far })] },
  ];
  try {
    await app.activate("wallet-a");
    const rows = [...app.host.querySelectorAll("button[aria-expanded]")].filter(b => b.textContent.includes("Payment request"));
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
    await app.expand("Payment request");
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
    assert.doesNotMatch(app.host.textContent, /Payment request/);
  } finally { await app.close(); }
});

// An introduction carrying a request this wallet paid and one it did not,
// accepted or dismissed from the unpaid one's row: the paid one stays
// listed once, paid, from the wallet's record, naming the payment that paid
// it (web/README.md, Activity).
test("real App: accepting or dismissing an introduction keeps the request it paid listed as paid", async () => {
  for (const way of ["accept", "dismiss"]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    const tickets = asking({ request: "tscsv1tickets", hash: "c0ffee", mailbox: "tickets-mailbox", amount: 8, memo: "tickets", paid: true, payments: [7] });
    const snacks = asking({ request: "tscsv1snacks", hash: "cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae", mailbox: "snacks-mailbox", amount: 3, memo: "snacks" });
    app.book.introductions = introducedBy([tickets, snacks]);
    const transfers = [{ id: "7", coin: "t", direction: "OUTGOING", status: "PRECONFIRMED", amount: 8, counterparty: "pays-tickets", recipientMailbox: "tickets-mailbox", created: "2026-11-20T00:00:00.000Z" }];
    app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: app.book.introductions, paidIntroduced: app.book.paidIntroduced, sentRequests: app.book.sent, receivedRequests: app.book.received, publicationFailure: null });
    const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
    try {
      await app.activate("wallet-a");
      await app.click("Activity");
      await app.expand("snacks");
      if (way === "accept") {
        await app.click("Add them as a contact");
        await app.fill("Name", "Alice");
        await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add contact"));
      } else {
        await app.click("Dismiss this request");
      }
      await app.settle(() => {});
      assert.equal(app.book.introductions.length, 0, `${way}: the introduction is gone`);
      const paid = rows().filter(row => row.includes("tickets"));
      assert.equal(paid.length, 1, `${way}: the paid request is listed once`);
      assert.match(paid[0], /Payment request.*Paid/, way);
      await app.expand("tickets");
      assert.match(app.host.textContent, /Paid by your payment of/, `${way}: naming its payment`);
      if (way === "accept") assert.ok(rows().some(row => /Alice requests/.test(row) && row.includes("snacks")), "the unpaid one is the contact's");
      else assert.ok(!rows().some(row => row.includes("snacks")), "the unpaid one is gone");
    } finally { await app.close(); }
  }
});

// A paid request the wallet recorded from one introducer's card, and still
// lists paid in another sender's forward kept for an unpaid request beside
// it: one Paid row, the record's, naming its payment; the unpaid request
// keeps its row, and only it waits on you (web/README.md, Activity).
test("real App: a paid request recorded from one card and listed paid in another's forward is one row", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const tickets = asking({ request: "tscsv1tickets", hash: "c0ffee", mailbox: "tickets-mailbox", amount: 8, memo: "tickets", paid: true, payments: [7] });
  const snacks = asking({ request: "tscsv1snacks", hash: "cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae", mailbox: "snacks-mailbox", amount: 3, memo: "snacks" });
  app.book.paidIntroduced = [{ card: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", hash: tickets.hash, mailbox: tickets.mailbox, amount: 8, memo: "tickets", timestamp: 1_800_000_000, paid_at: 1_800_000_100, payments: [7] }];
  app.book.introductions = [{ card: "tscsv1other", mailbox: "fa8eb302a0ed78280a270d5b6f8ebc22f278a4898ed6b7e162bb5820722259f0", timestamp: 1_800_000_000, requests: [tickets, snacks] }];
  const transfers = [{ id: "7", coin: "t", direction: "OUTGOING", status: "PRECONFIRMED", amount: 8, counterparty: "pays-tickets", recipientMailbox: "tickets-mailbox", created: "2026-11-20T00:00:00.000Z" }];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: app.book.introductions, paidIntroduced: app.book.paidIntroduced, sentRequests: app.book.sent, receivedRequests: app.book.received, publicationFailure: null });
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
  try {
    await app.activate("wallet-a");
    await app.click("Activity");
    const paid = rows().filter(row => row.includes("tickets"));
    assert.equal(paid.length, 1, "the paid request is listed once");
    assert.match(paid[0], /Payment request.*Paid/);
    assert.ok(rows().some(row => row.includes("snacks") && !/Paid/.test(row)), "the unpaid one is still listed");
    assert.equal(filterRadio(app, "Pending").getAttribute("aria-label"), "Pending, 1 waiting on you", "only the unpaid one waits on you");
    await app.expand("tickets");
    assert.match(app.host.textContent, /Paid by your payment of/, "naming its payment");
  } finally { await app.close(); }
});

// A paid row opened while it is listed from a live introduction stays open,
// with its details, when the wallet records the request from another
// sender's card and Activity reads it from that record: the row is the
// request's, by its hash, whichever card it is read from.
test("real App: an opened paid request stays open when it is read from another card's record", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const tickets = asking({ request: "tscsv1tickets", hash: "c0ffee", mailbox: "tickets-mailbox", amount: 8, memo: "tickets", paid: true, payments: [7] });
  const snacks = asking({ request: "tscsv1snacks", hash: "cacdd71825627f014342b616a8f578b3c79f7c5ea17056346a6fd0554aef89ae", mailbox: "snacks-mailbox", amount: 3, memo: "snacks" });
  app.book.introductions = [{ card: "tscsv1other", mailbox: "fa8eb302a0ed78280a270d5b6f8ebc22f278a4898ed6b7e162bb5820722259f0", timestamp: 1_800_000_000, requests: [tickets, snacks] }];
  const transfers = [{ id: "7", coin: "t", direction: "OUTGOING", status: "PRECONFIRMED", amount: 8, counterparty: "pays-tickets", recipientMailbox: "tickets-mailbox", created: "2026-11-20T00:00:00.000Z" }];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: app.book.introductions, paidIntroduced: app.book.paidIntroduced, sentRequests: app.book.sent, receivedRequests: app.book.received, publicationFailure: null });
  const row = () => [...app.host.querySelectorAll("button[aria-expanded]")].find(button => button.textContent.includes("tickets"));
  try {
    await app.activate("wallet-a");
    await app.click("Activity");
    await app.expand("tickets");
    assert.equal(row().getAttribute("aria-expanded"), "true");
    assert.match(app.host.textContent, /Paid by your payment of/);
    // The payment confirms; the wallet now lists the record it kept from
    // the original introducer's card.
    transfers[0] = { ...transfers[0], status: "COMPLETED" };
    app.book.paidIntroduced = [{ card: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", hash: tickets.hash, mailbox: tickets.mailbox, amount: 8, memo: "tickets", timestamp: 1_800_000_000, paid_at: 1_800_000_100, payments: [7] }];
    await app.emit();
    await app.settle(() => {});
    assert.equal([...app.host.querySelectorAll("li")].filter(li => li.textContent.includes("tickets")).length, 1, "still one row");
    assert.match(row().textContent, /7ae2/, "read from the record's card");
    assert.equal(row().getAttribute("aria-expanded"), "true", "still open");
    assert.match(app.host.textContent, /Paid by your payment of/, "with its details");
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

test("real App: an introduced request the balance does not cover is still paid through Send, which says so", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking({ amount: 9 })]);
  askingParsed(app, 9);
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    assert.doesNotMatch(app.host.textContent, /Not enough balance/, "the row leaves the balance to Send");
    await app.click("Add them as a contact");
    assert.ok([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"), "Add and pay is offered");
    await app.click("Cancel");
    await app.click("Pay this request");
    await app.settle(() => {});
    assert.equal(app.host.querySelector("h1")?.textContent, "Send");
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Not enough balance/, "Send says the balance does not cover it");
    assert.equal(app.contactCalls.some(c => c.name === "pay"), false, "and pays nothing");
  } finally { await app.close(); }
});

test("real App: a name or label form in the history is focused in the tap that opens it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  app.wallet.getHistory = async () => ({ transfers: [{ id: "3", coin: "f", direction: "OUTGOING", counterparty: "stranger-address", recipientMailbox: "stranger-mailbox", status: "COMPLETED", amount: 1, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
    requested: [], contacts: [], introductions: app.book.introductions, publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Add them as a contact");
    assert.equal(document.activeElement, app.host.querySelector('input[aria-label="Name"]'), "the introduction's name field");
    await app.click("Cancel");
    await app.click([...app.host.querySelectorAll("button[aria-expanded]")].find(b => !b.textContent.includes("Payment request")));
    await app.click("Add label");
    assert.equal(document.activeElement, app.host.querySelector('input[aria-label="Label"]'), "a payment's label field");
  } finally { await app.close(); }
});

// Every payment row takes a label of its own, kept in this browser for that
// entry (its coin) and shown first on its meta line; a request's row takes
// none (web/README.md, Activity).
const labelNames = () => ({
  refresh: async () => [], status: async () => ({ max_bundles: 4 }), collect: async () => [], topUp: async () => {},
  list: async () => ({ tips: [{ payment: "0", handle: "max", status: "waiting", escrow: "e".repeat(64), expires_at: 1_800_000_000 }] }),
});
const labelled = (id, fields) => ({ id, coin: `coin-${id}`, direction: "OUTGOING", status: "COMPLETED", amount: 2, counterparty: `address-${id}`, recipientMailbox: `mailbox-${id}`, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z", ...fields });
const labelHistory = (app) => {
  app.wallet.getHistory = async () => ({ transfers: [
    labelled("0"),
    labelled("1", { lightning: { state: "paid", kind: "invoice", to: "lnbc1" } }),
    labelled("2", { counterparty: "stranger-address" }),
    labelled("3", { direction: "INCOMING", counterparty: "own-address", recipientMailbox: null }),
  ], requested: [], contacts: [], introductions: [], publicationFailure: null });
};
// The meta line of the row whose tap target shows `text`.
const metaOf = (app, text) => [...app.host.querySelectorAll("button[aria-expanded]")].find(button => button.textContent.includes(text))
  .querySelector(".min-w-0.flex-1").children[1].textContent;

test("real App: a sent payment, a tip, a Lightning payment and a received payment each offer Add label", async () => {
  const app = await harness({ initiallyActive: "wallet-a", names: labelNames() });
  labelHistory(app);
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    for (const row of ["Tip to @max", "Paid over Lightning", "Sent to stranger-address", "Received"]) {
      assert.ok(app.expandable(row), `${row}: opens`);
      await app.expand(row);
      assert.ok(app.button("Add label"), `${row}: offers Add label`);
      assert.equal(app.button("Name"), undefined, `${row}: and no Name`);
      await app.expand(row);
    }
  } finally { await app.close(); }
});

test("real App: a label is shown first on its row's meta line, edited, removed, and kept for a reload", async () => {
  const stored = new Map();
  const app = await harness({ initiallyActive: "wallet-a", names: labelNames(), stored });
  labelHistory(app);
  // Each change goes into the wallet's app data at once, not at the next cycle.
  let syncs = 0;
  app.wallet.syncAppData = async () => { syncs += 1; };
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await app.expand("Sent to stranger-address");
    await app.click("Add label");
    assert.equal(document.activeElement, app.host.querySelector('input[aria-label="Label"]'), "its field is focused in the tap");
    await app.fill("Label", "  Rent share  ");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Save"));
    await app.settle(() => {});
    assert.match(metaOf(app, "Sent to stranger-address"), /^Rent share · /, "the label first, trimmed");
    assert.ok([...app.host.querySelectorAll("button[aria-expanded]")].some(b => b.textContent.startsWith("Sent to stranger-address")), "the title is unchanged");
    assert.doesNotMatch(metaOf(app, "Paid over Lightning"), /Rent share/, "another entry has none");
    assert.deepEqual(JSON.parse(app.metadata.getItem("glass_entry_labels")), { "coin:coin-2": "Rent share" }, "kept by its coin");
    assert.equal(syncs, 1, "a label given is written into the wallet's app data");
    assert.ok(app.button("Edit label"), "the action is now Edit label");
    await app.click("Edit label");
    assert.equal(app.host.querySelector('input[aria-label="Label"]').value, "Rent share");
    await app.fill("Label", "Rent");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Save"));
    await app.settle(() => {});
    assert.match(metaOf(app, "Sent to stranger-address"), /^Rent · /);
    assert.equal(syncs, 2, "and so is one edited");
  } finally { await app.close(); }

  const reopened = await harness({ initiallyActive: "wallet-a", names: labelNames(), stored });
  labelHistory(reopened);
  let removals = 0;
  reopened.wallet.syncAppData = async () => { removals += 1; };
  try {
    await reopened.activate("wallet-a"); await reopened.emit();
    await reopened.click("Activity");
    assert.match(metaOf(reopened, "Sent to stranger-address"), /^Rent · /, "kept for a reload");
    await reopened.expand("Sent to stranger-address");
    await reopened.click("Edit label");
    await reopened.click([...reopened.host.querySelectorAll("form button")].find(b => b.textContent === "Remove label"));
    await reopened.settle(() => {});
    assert.doesNotMatch(metaOf(reopened, "Sent to stranger-address"), /Rent/, "Remove label clears it");
    assert.ok(reopened.button("Add label"), "and offers Add label again");
    assert.deepEqual(JSON.parse(reopened.metadata.getItem("glass_entry_labels")), {});
    assert.equal(removals, 1, "a label removed is written into the wallet's app data at once");
  } finally { await reopened.close(); }
});

test("real App: Activity's search finds a payment by its label", async () => {
  const app = await harness({ initiallyActive: "wallet-a", names: labelNames(), seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_entry_labels", JSON.stringify({ "coin:coin-3": "Bike sale" }));
  } });
  labelHistory(app);
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.match(metaOf(app, "Received"), /^Bike sale · /);
    await app.click("Search activity");
    await app.fill("Search activity", "bike");
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /Received/);
  } finally { await app.close(); }
});

test("real App: a request's row offers no label, and a name given to a mailbox still names its payment", async () => {
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_payees", JSON.stringify({ "mailbox:stranger-mailbox": "name:Bob" }));
  } });
  app.book.introductions = introducedBy([asking()]);
  app.wallet.getHistory = async () => ({ transfers: [{ id: "3", coin: "f", direction: "OUTGOING", counterparty: "stranger-address", recipientMailbox: "stranger-mailbox", status: "COMPLETED", amount: 1, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
    requested: [], contacts: [], introductions: app.book.introductions, publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.ok([...app.host.querySelectorAll("button[aria-expanded]")].some(b => b.textContent.startsWith("Paid Bob")), "the payment reads Paid Bob");
    await app.expand("Payment request");
    assert.equal(app.button("Add label"), undefined, "a request's row takes no label");
    await app.expand("Payment request");
    await app.expand("Paid Bob");
    assert.ok(app.button("Add label"), "the payment's row does");
  } finally { await app.close(); }
});

test("real App: an opened row shows its title and meta line whole, a closed one cuts them to a line", async () => {
  const names = {
    refresh: async () => [], status: async () => ({ max_bundles: 4 }), collect: async () => [], topUp: async () => {},
    list: async () => ({ tips: [{ payment: "0", handle: "max", status: "waiting", escrow: "e".repeat(64), expires_at: 1_800_000_000 }] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getHistory = async () => ({ transfers: [{ id: "0", coin: "c", direction: "OUTGOING", status: "COMPLETED", amount: 2, counterparty: "a".repeat(64), courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
    requested: [], contacts: [], introductions: [], publicationFailure: null });
  // The tip row's title and meta line, under its tap target.
  const lines = () => {
    const row = [...app.host.querySelectorAll("button[aria-expanded]")].find(button => button.textContent.includes("@max"));
    return [...row.querySelector(".min-w-0.flex-1").children];
  };
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.match(lines()[1].textContent, /Waiting for @max to claim/);
    assert.equal(lines()[1].getAttribute("title"), lines()[1].textContent, "the meta line is its own tooltip");
    for (const line of lines()) assert.ok(line.classList.contains("truncate"), "closed, each line is cut short");
    await app.expand("@max");
    for (const line of lines()) {
      assert.ok(!line.classList.contains("truncate"), "opened, no line is cut short");
      assert.ok(line.classList.contains("whitespace-normal"), "and each wraps");
    }
    await app.expand("@max");
    for (const line of lines()) assert.ok(line.classList.contains("truncate"), "closed again, each is cut short again");
  } finally { await app.close(); }
});

test("real App: only the bottom navigation opens wallet Settings from Request", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  try {
    await app.activate("wallet-a");
    await app.click("Home");
    await app.click("Request");
    assert.equal(app.host.querySelector("h1").textContent, "Request");
    assert.ok(app.button("Copy link"));
    assert.ok(app.button("Choose a contact to ask"));
    assert.equal(app.button("Request settings"), undefined);
    assert.equal(app.button("Hold for backup"), undefined);
    const settings = [...app.host.querySelectorAll("button")].filter(button => button.textContent === "Settings");
    assert.equal(settings.length, 1);
    assert.ok(settings[0].closest("nav"));
    await app.click(settings[0]);
    assert.ok(app.button("Hold for backup"));
    assert.ok(app.button("Attach my card by default"));
    assert.ok(app.button("Accept contact cards with payments"));
    assert.match(app.host.textContent, /Courier.*Import a coin proof/);
  } finally { await app.close(); }
});

test("real App: Settings can add a courier, and Request uses the updated request", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  let courier = app.wallet.courier();
  app.wallet.courier = () => courier;
  app.wallet.checkCourier = async url => { if (url === "https://down.test") throw new Error("That courier did not answer"); };
  app.wallet.setCourier = async url => { courier = { ...courier, current: url, known: [...courier.known, url] }; };
  app.wallet.nameCourier = async request => `${request}-at-${new URL(courier.current).host}`;
  const row = text => [...app.host.querySelectorAll("button")].find(button => button.textContent.includes(text));
  const field = () => app.host.querySelector('input[aria-label="Courier URL"]');
  try {
    await app.activate("wallet-a");
    await app.click("Home");
    await app.click("Request");
    await app.click("Copy link");
    assert.match(app.copied.at(-1), /any-wallet-a$/);
    await app.click("Settings");
    await app.click(row("Where your requests say the proof should go"));
    assert.ok(row("No courier"), "the courier list is visible");
    await app.click("Add a courier");
    assert.ok(field());
    assert.equal(document.activeElement, field());
    assert.equal(row("No courier"), undefined);
    assert.equal(app.button("Add a courier"), undefined);
    await app.click("Close the courier form");
    assert.equal(Boolean(field()), false);
    assert.ok(row("No courier") && app.button("Add a courier"));
    await app.click("Add a courier");
    await app.fill("Courier URL", "https://down.test");
    await app.click("Add");
    assert.ok(field(), "a courier that does not answer leaves the form open");
    assert.match(app.host.textContent, /That courier did not answer/);
    await app.fill("Courier URL", "https://other.test/");
    await app.click("Add");
    assert.equal(Boolean(field()), false);
    assert.equal(row("other.test")?.getAttribute("aria-pressed"), "true");
    assert.deepEqual(app.boundCalls.filter(call => call.name === "setCourier"), [{ name: "setCourier", held: true }]);
    await app.click("Close courier settings");
    assert.ok(app.button("Hold for backup"));
    await app.click("Home");
    await app.click("Request");
    await app.click("Copy link");
    assert.match(app.copied.at(-1), /any-wallet-a-at-other\.test$/);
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
    assert.equal(app.host.textContent.match(/Payment request/g)?.length, 2, "a request paid is listed as paid, landed or not");
    assert.equal(app.host.querySelector('button[aria-label="Pay this request"]'), null, "with nothing to do");
    await show([asking({ paid: true, settled: true }), asking({ ...other, paid: true, settled: true })]);
    assert.equal(dismissed(), 1, "nothing is left to decide");
    await app.emit();
    assert.equal(app.host.textContent.match(/Payment request.{0,80}Paid/g)?.length, 2, "dismissed, each is listed from the wallet's record of it");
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
    assert.match(app.host.textContent, /Payment request/);
    assert.equal(app.host.querySelector("h1").textContent, "Activity");
    app.wallet.getHistory = async () => ({ transfers: [{ id: "9", coin: "e", direction: "OUTGOING", counterparty: "asking-address", recipientMailbox: "asking-mailbox", status: "COMPLETED", amount: 5, created: "2026-11-16T00:00:00.000Z" }],
      requested: [], contacts: [], introductions: [{ card: "tscsv1introducer", mailbox: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", timestamp: 1_800_000_000, requests: [{ ...asking, paid: true, settled: true }] }], publicationFailure: null });
    await app.emit();
    assert.match(app.host.textContent, /Payment request.{0,80}Paid/, "its row stays, Paid, beside its payment's");
    assert.match(app.host.textContent, /Sent to asking-address/);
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
    await app.click("Settings");
    await app.click("Accept contact cards with payments");
    await app.click("Activity");
    await app.settle(() => {});
    assert.equal(app.metadata.getItem("glass_accept_cards"), "false", "kept with this wallet's metadata");
    assert.match(app.host.textContent, /Received/);
    // The row opens for its label alone: the card is not surfaced.
    await app.expand("Received");
    assert.ok(app.button("Add label"));
    assert.equal(app.button("Add as contact"), undefined, "the card is not surfaced");
    await app.expand("Received");
    await app.click("Settings");
    await app.click("Accept contact cards with payments");
    await app.click("Activity");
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
    assert.equal(!!app.button("Tell Alice it was me"), true, "Alice can be told");
    await app.click("Tell Alice it was me");
    assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "true", "reviewed: Alice told");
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

test("real App: an introduction's payment asks the wallet to find its request open, tells nobody and attaches no card", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  askingParsed(app);
  // Sharing the card is on, and the payee could take one: still none.
  app.wallet.contactBook.shareCard = async () => true;
  const paid = [];
  // Another tab paid this request since this row was listed.
  app.wallet.pay = async (to, amount, options) => {
    paid.push({ to, tell: options.tellSender, attach: options.attachCard, open: options.requireUnpaid === true });
    throw Object.assign(paymentFailure("This request was already paid or dismissed, or is in this payment twice; nothing was sent"), { requestAlreadySettled: true });
  };
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Pay this request");
    await app.settle(() => {});
    assert.doesNotMatch(app.host.textContent, /Attach my contact card/, "no card offered to someone who is no contact");
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.deepEqual(paid, [{ to: "tscsv1asking", tell: false, attach: false, open: true }]);
    assert.match(app.host.textContent, /already paid or dismissed/, "Send says nothing was sent");
  } finally { await app.close(); }
});

test("real App: an introduction's payment stays anonymous where a contact also asked at its mailbox", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  // Alice, a contact, sent a request to the same mailbox: the wallet names
  // her as the payee it could tell.
  app.book.contacts = [alice];
  app.book.requested = [{ ...fromAlice, memo: "rent" }];
  askingParsed(app);
  const parse = app.wallet.parseRequest;
  app.wallet.parseRequest = async request => request === "alice-asks" ? { address: request, mailbox: "asking-mailbox", courier: "https://courier.test", card: false, amount: 5 } : parse(request);
  app.wallet.contactBook.shareCard = async () => true;
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, tell: options.tellSender === true, attach: options.attachCard, introduced: !!options.reviewed.listed?.introduced }); };
  try {
    assert.equal((await app.wallet.contactBook.recipient("tscsv1asking")).attribution?.name, "Alice", "the wallet would tell Alice");
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Pay this request");
    await app.settle(() => {});
    assert.equal(app.host.querySelector("h1")?.textContent, "Send");
    // Any switch offered is turned on, as a payer could: the payment must
    // still tell nobody and carry no card.
    const offered = [...app.host.querySelectorAll('button[aria-label^="Tell "], button[aria-label="Attach my contact card"]')].map(b => b.getAttribute("aria-label"));
    for (const label of offered) if (app.button(label).getAttribute("aria-pressed") !== "true") await app.click(label);
    await app.click("Slide to send");
    await app.settle(() => {});
    assert.deepEqual(paid, [{ to: "tscsv1asking", tell: false, attach: false, introduced: true }], "the intent tells nobody and carries no card");
    assert.deepEqual(offered, [], "no Tell for a request from someone who is no contact, and no card");
  } finally { await app.close(); }
});

test("real App: Add and pay opens no Send once another copy of the wallet replaced the one that accepted the contact", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  askingParsed(app);
  const paid = [];
  app.wallet.pay = async (to) => { paid.push(to); };
  // The acceptance is saved slowly: the wallet's call is made, and answers
  // only once another copy has taken this one's place.
  let saved;
  const accept = app.wallet.contactBook.acceptIntroduction;
  app.wallet.contactBook.acceptIntroduction = async (...args) => { await new Promise(resolve => { saved = resolve; }); return accept(...args); };
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"));
    assert.equal(typeof saved, "function", "the acceptance is being saved");
    app.replaceCopy();
    await app.emit();
    await app.click("Settings");
    await app.settle(() => saved());
    await app.settle(() => {});
    assert.notEqual(app.host.querySelector("h1")?.textContent, "Send", "the replacement wallet opens no Send");
    assert.deepEqual(paid, []);
  } finally { await app.close(); }
});

test("real App: Add and pay opens no Send once the wallet was switched while the acceptance was saved, though no refresh since was read", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  askingParsed(app);
  const paid = [];
  app.wallet.pay = async (to) => { paid.push(to); };
  let saved;
  const accept = app.wallet.contactBook.acceptIntroduction;
  app.wallet.contactBook.acceptIntroduction = async (...args) => { await new Promise(resolve => { saved = resolve; }); return accept(...args); };
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"));
    assert.equal(typeof saved, "function", "the acceptance is being saved");
    // Another wallet is put in place as the acceptance is saved, and the
    // refresh that follows it reads nothing: the screen has not caught up
    // with the switch when the acceptance answers.
    app.wallet.getBalance = async () => { throw new Error("The wallet could not be read"); };
    await app.settle(() => { app.metadata.activate("wallet-b"); saved(); });
    await app.settle(() => {});
    assert.notEqual(app.host.querySelector("h1")?.textContent, "Send", "the other wallet opens no Send");
    assert.deepEqual(paid, []);
  } finally { await app.close(); }
});

test("real App: Add and pay opens no Send once its form was cancelled, though the contact is still added", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  askingParsed(app);
  const paid = [];
  app.wallet.pay = async (to) => { paid.push(to); };
  let saved;
  let accepted = false;
  const accept = app.wallet.contactBook.acceptIntroduction;
  app.wallet.contactBook.acceptIntroduction = async (...args) => { await new Promise(resolve => { saved = resolve; }); const contact = await accept(...args); accepted = true; return contact; };
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"));
    assert.equal(typeof saved, "function", "the acceptance is being saved");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Cancel"));
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "Cancel closes the form");
    await app.settle(() => saved());
    await app.settle(() => {});
    assert.equal(accepted, true, "the acceptance under way is saved all the same");
    assert.notEqual(app.host.querySelector("h1")?.textContent, "Send", "a cancelled Add and pay opens no Send");
    assert.deepEqual(paid, []);
  } finally { await app.close(); }
});

test("real App: Add and pay opens Send though the introduction left the book and its row closed before the acceptance answered", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  askingParsed(app);
  // Accepted, the introduction leaves the book, and a refresh shows that
  // (its row, the form in it, gone) before the acceptance answers.
  let saved;
  let answered;
  const done = new Promise(resolve => { answered = resolve; });
  const accept = app.wallet.contactBook.acceptIntroduction;
  app.wallet.contactBook.acceptIntroduction = async (...args) => {
    await new Promise(resolve => { saved = resolve; });
    const contact = await accept(...args);
    app.book.introductions = [];
    await app.emit();
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "the form is gone before the acceptance answers");
    answered();
    return contact;
  };
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"));
    assert.equal(typeof saved, "function", "the acceptance is being saved");
    saved();
    await done;
    await app.settle(() => {});
    await app.settle(() => {});
    assert.equal(app.host.querySelector("h1")?.textContent, "Send", "Add and pay opens Send");
  } finally { await app.close(); }
});

test("real App: Add and pay opens no Send once another copy of the wallet replaced it while the acceptance was saved, though no refresh since was read", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking()]);
  askingParsed(app);
  const paid = [];
  app.wallet.pay = async (to) => { paid.push(to); };
  let saved;
  const accept = app.wallet.contactBook.acceptIntroduction;
  app.wallet.contactBook.acceptIntroduction = async (...args) => { await new Promise(resolve => { saved = resolve; }); return accept(...args); };
  try {
    await app.activate("wallet-a");
    await app.expand("Payment request");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"));
    assert.equal(typeof saved, "function", "the acceptance is being saved");
    // Another copy of the same words takes this one's place, and the
    // refresh after the acceptance reads nothing: the screen still shows
    // the copy before, at the same generation.
    app.replaceCopy();
    app.wallet.getBalance = async () => { throw new Error("The wallet could not be read"); };
    await app.settle(() => saved());
    await app.settle(() => {});
    assert.notEqual(app.host.querySelector("h1")?.textContent, "Send", "the replacement opens no Send");
    assert.deepEqual(paid, []);
  } finally { await app.close(); }
});

for (const outcome of ["saved", "refused"]) test(`real App: an add the user cancelled, ${outcome} later, leaves a name form opened since on another request as it is`, async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  // Two introductions, each carrying a request: lunch, and rent.
  app.book.introductions = [
    ...introducedBy([asking()]),
    { card: "tscsv1second", mailbox: "cd".repeat(32), timestamp: 1_800_000_000, requests: [asking({ request: "tscsv1rent", hash: "ab".repeat(32), mailbox: "rent-mailbox", memo: "rent" })] },
  ];
  askingParsed(app);
  let saved;
  let refuse;
  const accept = app.wallet.contactBook.acceptIntroduction;
  app.wallet.contactBook.acceptIntroduction = async (...args) => {
    await new Promise((resolve, reject) => { saved = resolve; refuse = reject; });
    return accept(...args);
  };
  try {
    await app.activate("wallet-a");
    await app.expand("lunch");
    await app.click("Add them as a contact");
    await app.fill("Name", "Dana");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Add and pay"));
    assert.equal(typeof saved, "function", "the acceptance is being saved");
    await app.click([...app.host.querySelectorAll("form button")].find(b => b.textContent === "Cancel"));
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "Cancel closes the form");
    // Another request's form opened, a name typed, before the first add answers.
    await app.expand("rent");
    await app.click("Add them as a contact");
    await app.fill("Name", "Eve");
    await app.settle(() => (outcome === "saved" ? saved() : refuse(new Error("The contact book could not be saved"))));
    await app.settle(() => {});
    assert.equal(app.host.querySelector('input[aria-label="Name"]')?.value, "Eve", "the newer form stays open with its name");
    assert.doesNotMatch(app.host.textContent, /could not be saved|Could not add the contact/, "the earlier add's error is not the newer form's");
    assert.notEqual(app.host.querySelector("h1")?.textContent, "Send");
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
    await app.click("Choose a contact to ask");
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

test("real App: a contact is removed on a second tap that says its open request is cancelled, and its requests stay in the history from Someone", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.requested = [fromAlice];
  app.book.sent = [{ contact: 1, contact_name: "Alice", ...sentToAlice, address: "sent-to-alice", created: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
  app.book.received = [
    { id: fromAlice.id, contact: 1, contact_name: "Alice", hash: fromAlice.hash, mailbox: "mailbox-of-alice-asks", amount: 5, memo: "lunch", received: 1_800_000_000, state: "open", changed_at: 1_800_000_000 },
    { id: "taken-back-1", contact: 1, contact_name: "Alice", hash: "taken-back", mailbox: "mailbox-of-alice-taxi", amount: 3, memo: "taxi", received: 1_800_000_000, state: "cancelled", changed_at: 1_800_000_000 },
  ];
  try {
    await app.activate("wallet-a");
    for (const title of [/Alice requests/, /Alice deleted their request/, /You asked Alice/]) assert.match(app.host.textContent, title);
    await app.click("Contacts");
    await app.click("Alice"); await app.click("Edit Alice");
    await app.click("Remove contact");
    assert.equal(app.contactCalls.some(c => c.name === "remove"), false, "removing asks first");
    assert.match(app.host.textContent, /Your open request to Alice will be cancelled\. They are not told of the removal.*still arrives, without their name\./);
    await app.click("Tap again to remove");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "remove").args), "[1]");
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "the list again");
    assert.equal(app.button("Alice"), undefined);
    await app.click("Activity");
    assert.doesNotMatch(app.host.textContent, /Alice|A contact|You asked/i);
    assert.match(app.host.textContent, /Someone requests/, "their open request stays, declined here");
    assert.match(app.host.textContent, /Never paid · lunch/);
    assert.match(app.host.textContent, /Someone deleted their request/, "and the one they took back");
    assert.equal(app.tappable("Someone requests"), false, "a declined request has nothing to open");
  } finally { await app.close(); }
});

// A contact's row (web/README.md, A contact's actions): Remove beside Edit
// asks for a second tap, saying what becomes of the open requests sent to
// the contact, and a closed row forgets the first tap.
test("real App: a contact is removed from its row on a second tap, which first says what becomes of its open requests", async () => {
  const ask = (hash, state) => ({ contact: 1, contact_name: "Alice", request: hash, hash, address: hash, amount: 5, memo: "", created: 1_800_000_000, state, changed_at: 1_800_000_000 });
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.sent = [ask("a", "open")];
  try {
    await contactsMode(app);
    await app.click("Alice");
    const actions = app.host.querySelector('[role="group"][aria-label="Contact actions"]');
    assert.deepEqual([...actions.querySelectorAll("button")].map((b) => b.getAttribute("aria-label")), ["Send to Alice", "Request from Alice", "Edit Alice", "Remove Alice"]);
    await app.click("Remove Alice");
    assert.equal(app.contactCalls.some(c => c.name === "remove"), false, "the first tap asks");
    assert.ok(app.button("Remove Alice?"));
    assert.equal(app.host.querySelector('[role="status"]').textContent, "Removing Alice cancels it.");
    // Closing the row forgets the first tap.
    await app.click("Alice"); await app.click("Alice");
    assert.ok(app.button("Remove Alice"), "a reopened row asks again");
    assert.equal(app.button("Remove Alice?"), undefined);
    assert.equal(app.host.querySelector('[role="status"]'), null);
    await app.click("Remove Alice");
    await app.click("Remove Alice?");
    assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "remove").args), "[1]");
    assert.equal(app.button("Alice"), undefined, "gone from the list");
  } finally { await app.close(); }
});

test("real App: a row's Remove says a pending or courierless contact's open requests are only forgotten, and nothing with none", async () => {
  const ask = (hash, state) => ({ contact: 1, contact_name: "Alice", request: hash, hash, address: hash, amount: 5, memo: "", created: 1_800_000_000, state, changed_at: 1_800_000_000 });
  const line = async (contact, sent) => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.contacts = [contact]; app.book.sent = sent;
    try {
      await contactsMode(app);
      await app.click("Alice");
      await app.click("Remove Alice");
      assert.equal(app.contactCalls.some(c => c.name === "remove"), false);
      return app.host.querySelector('[role="status"]')?.textContent ?? null;
    } finally { await app.close(); }
  };
  const sent = [ask("a", "open"), ask("b", "open"), ask("c", "cancelled")];
  assert.equal(await line(alice, sent), "Removing Alice cancels them.");
  assert.equal(await line({ ...alice, pending: true }, sent), "Removing Alice cannot cancel them before they accept: they are forgotten, and could still be paid.");
  assert.equal(await line({ ...alice, card_courier: null }, [ask("a", "open")]), "Removing Alice cannot cancel it: it is forgotten, and could still be paid.");
  // With no open request there is no line.
  assert.equal(await line(alice, [ask("c", "cancelled")]), null);
  assert.equal(await line(alice, []), null);
  assert.equal(await line({ ...alice, pending: true }, []), null);
});

// The click handler `button` is rendered with now, kept to be called later
// as a tap on it that lands after the app moved on: a closing row's
// actions stay on screen with their last render while the row collapses
// (here the exit ends at once, so the tap is made through the handler).
const staleTap = (button) => {
  const { onClick } = Object.entries(button).find(([key]) => key.startsWith("__reactProps$"))[1];
  return async () => { await act(async () => { onClick({ preventDefault() {}, stopPropagation() {}, currentTarget: button, target: button }); await tick(); }); };
};

test("real App: a closing row's confirmed Remove does nothing once another row is open", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, bob];
  try {
    await contactsMode(app);
    await app.click("Alice");
    await app.click("Remove Alice");
    const stale = staleTap(app.button("Remove Alice?"));
    await app.click("Bob");
    await stale();
    assert.equal(app.contactCalls.some(c => c.name === "remove"), false, "Alice stays");
    assert.ok(app.button("Alice"));
    assert.ok(app.button("Remove Bob"), "Bob's row stays open");
    assert.equal(app.button("Remove Bob?"), undefined, "and is not armed by the stale tap");
  } finally { await app.close(); }
});

test("real App: a row's Remove is asked once while it runs, and a row opened meanwhile stays open", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, bob];
  const remove = app.wallet.contactBook.remove;
  let release;
  app.wallet.contactBook.remove = async (id) => {
    await new Promise((resolve) => { release = resolve; });
    return remove(id);
  };
  try {
    await contactsMode(app);
    await app.click("Alice");
    await app.click("Remove Alice");
    const confirm = app.button("Remove Alice?");
    const staleConfirm = staleTap(confirm);
    await app.click(confirm);
    assert.equal(app.contactCalls.filter(c => c.name === "remove").length, 0, "still waiting");
    assert.equal(app.button("Remove Alice").disabled, true, "greyed while it runs");
    // Taps while it runs, the stale confirmation's among them, ask nothing.
    await staleConfirm();
    await staleTap(app.button("Remove Alice"))();
    assert.equal(app.button("Remove Alice?"), undefined, "not armed again");
    await app.click("Bob");
    assert.equal(app.button("Remove Bob").disabled, true);
    await act(async () => { release(); await tick(); });
    assert.equal(JSON.stringify(app.contactCalls.filter(c => c.name === "remove").map(c => c.args)), "[[1]]", "removed once");
    assert.equal(app.button("Alice"), undefined, "gone from the list");
    assert.ok(app.button("Remove Bob"), "Bob's row stays open");
    assert.equal(app.button("Remove Bob").disabled, false);
  } finally { await app.close(); }
});

// The removal running is the host's, above the tabs: Contacts left and
// opened again before the wallet answers shows it still running.
test("real App: a row's removal still runs, greyed and asked once, after Contacts is left and opened again", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, bob];
  const remove = app.wallet.contactBook.remove;
  let release;
  let asked = 0;
  app.wallet.contactBook.remove = async (id) => {
    asked++;
    await new Promise((resolve) => { release = resolve; });
    return remove(id);
  };
  try {
    await contactsMode(app);
    await app.click("Alice");
    await app.click("Remove Alice");
    await app.click("Remove Alice?");
    assert.equal(asked, 1);
    await app.click("Settings");
    await app.click("Contacts");
    await app.click("Alice");
    assert.equal(app.button("Remove Alice").disabled, true, "still greyed");
    assert.equal(app.button("Edit Alice").disabled, true);
    await staleTap(app.button("Remove Alice"))();
    await staleTap(app.button("Remove Alice"))();
    assert.equal(app.button("Remove Alice?"), undefined, "not armed again");
    await app.click("Bob");
    assert.equal(app.button("Remove Bob").disabled, true, "every row's Remove");
    assert.equal(app.button("Edit Bob").disabled, false, "only the Edit of the contact going");
    assert.equal(asked, 1, "not asked again");
    await act(async () => { release(); await tick(); });
    assert.equal(JSON.stringify(app.contactCalls.filter(c => c.name === "remove").map(c => c.args)), "[[1]]", "removed once");
    assert.equal(app.button("Alice"), undefined, "gone from the list");
    assert.equal(app.button("Remove Bob").disabled, false);
  } finally { await app.close(); }
});

// Why a removal failed is the host's too: the Contacts list shown when it
// answers says so, once, whether or not the tab was left meanwhile.
test("real App: a row's removal that fails after Contacts is left and opened again says why on the list shown", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, bob];
  let fail;
  app.wallet.contactBook.remove = async () => {
    await new Promise((resolve, reject) => { fail = reject; });
  };
  const alerts = () => [...app.host.querySelectorAll('[role="alert"]')].map((el) => el.textContent);
  try {
    await contactsMode(app);
    await app.click("Alice");
    await app.click("Remove Alice");
    await app.click("Remove Alice?");
    await app.click("Settings");
    await app.click("Contacts");
    await act(async () => { fail(new Error("the courier is down")); await tick(); });
    assert.deepEqual(alerts(), ["the courier is down"], "shown once, on the list opened again");
    assert.ok(app.button("Alice"), "Alice stays");
    await app.click("Alice");
    assert.equal(app.button("Remove Alice").disabled, false, "Remove is enabled again");
    await app.click("Dismiss");
    assert.deepEqual(alerts(), [], "dismissed");
    // The same failure without leaving the tab shows once too.
    await app.click("Remove Alice");
    await app.click("Remove Alice?");
    assert.deepEqual(alerts(), [], "cleared while the next runs");
    await act(async () => { fail(new Error("the courier is down")); await tick(); });
    assert.deepEqual(alerts(), ["the courier is down"]);
    assert.equal(app.button("Remove Alice").disabled, false);
  } finally { await app.close(); }
});

test("real App: a removal asked on a contact's page shows its failure there only, or on the list if the page was left", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  let fail;
  app.wallet.contactBook.remove = async () => {
    await new Promise((resolve, reject) => { fail = reject; });
  };
  const alerts = () => [...app.host.querySelectorAll('[role="alert"]')].map((el) => el.textContent);
  try {
    await contactsMode(app);
    await app.click("Alice"); await app.click("Edit Alice");
    await app.click("Remove contact");
    await app.click("Tap again to remove");
    await act(async () => { fail(new Error("the courier is down")); await tick(); });
    assert.deepEqual(alerts(), ["the courier is down"], "on the page, once");
    assert.ok(app.button("Tap again to remove"), "the page stays");
    // Kept by the host: back on the list it is the list's, still once,
    // and on the page again it is the page's.
    await app.click("Contact list");
    assert.deepEqual(alerts(), ["the courier is down"], "on the list, once");
    await app.click("Alice"); await app.click("Edit Alice");
    assert.deepEqual(alerts(), ["the courier is down"], "on the page again, once");
    await app.click("Dismiss");
    assert.deepEqual(alerts(), [], "dismissed on the page");
    await app.click("Contact list");
    assert.deepEqual(alerts(), [], "and on the list");
    // Asked again, then the page is left before it answers.
    await app.click("Alice"); await app.click("Edit Alice");
    await app.click("Remove contact");
    await app.click("Tap again to remove");
    await app.click("Contact list");
    await act(async () => { fail(new Error("the courier is down")); await tick(); });
    assert.deepEqual(alerts(), ["the courier is down"], "on the list, once");
    assert.ok(app.button("Alice"));
  } finally { await app.close(); }
});

// A removal saved though its call failed: the refresh after it drops the
// contact, so the page goes back to the list as the call answers, and the
// list, not the page that closed, says why.
test("real App: a removal asked on a contact's page that fails after the contact was removed says why on the list it goes back to", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const remove = app.wallet.contactBook.remove;
  let fail;
  app.wallet.contactBook.remove = async (id) => {
    await remove(id);
    await new Promise((resolve, reject) => { fail = reject; });
  };
  const alerts = () => [...app.host.querySelectorAll('[role="alert"]')].map((el) => el.textContent);
  try {
    await contactsMode(app);
    await app.click("Alice"); await app.click("Edit Alice");
    await app.click("Remove contact");
    await app.click("Tap again to remove");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'), "the page, while it runs");
    await act(async () => { fail(new Error("the courier is down")); await tick(); });
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "the list again");
    assert.equal(app.button("Alice"), undefined, "without her");
    assert.deepEqual(alerts(), ["the courier is down"], "on the list, once");
    await app.click("Dismiss");
    assert.deepEqual(alerts(), []);
  } finally { await app.close(); }
});

test("real App: Edit is greyed on the row being removed, and a contact's page goes back to the list once the wallet no longer has the contact", async () => {
  const bob = { ...alice, id: 2, name: "Bob", card: "bob-card" };
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice, bob];
  const remove = app.wallet.contactBook.remove;
  let release;
  app.wallet.contactBook.remove = async (id) => {
    await new Promise((resolve) => { release = resolve; });
    return remove(id);
  };
  try {
    await contactsMode(app);
    await app.click("Alice");
    assert.equal(app.button("Edit Alice").disabled, false);
    await app.click("Remove Alice");
    await app.click("Remove Alice?");
    assert.equal(app.button("Edit Alice").disabled, true, "greyed while she is removed");
    await act(async () => { release(); await tick(); });
    assert.equal(app.button("Alice"), undefined);
    app.wallet.contactBook.remove = remove;
    // Bob's page, open when the wallet loses him (another tab removed him).
    await app.click("Bob"); await app.click("Edit Bob");
    assert.ok(app.host.querySelector('input[aria-label="Name"]'), "Bob's page");
    app.book.contacts = [];
    await app.emit();
    assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "the list again");
    assert.equal(app.button("Bob"), undefined);
  } finally { await app.close(); }
});

test("real App: Remove contact's first tap counts the open requests, says a pending contact's are only forgotten, and is plain with none", async () => {
  const ask = (hash, state) => ({ contact: 1, contact_name: "Alice", request: hash, hash, address: hash, amount: 5, memo: "", created: 1_800_000_000, state, changed_at: 1_800_000_000 });
  const warning = async (contact, sent) => {
    const app = await harness({ initiallyActive: "wallet-a" });
    app.book.contacts = [contact]; app.book.sent = sent;
    try {
      await contactsMode(app);
      await app.click("Alice"); await app.click("Edit Alice");
      await app.click("Remove contact");
      assert.equal(app.contactCalls.some(c => c.name === "remove"), false);
      return app.host.querySelector('[role="status"]').textContent;
    } finally { await app.close(); }
  };
  const told = "They are not told of the removal, and what they pay you still arrives, without their name.";
  const sent = [ask("a", "open"), ask("b", "open"), ask("c", "cancelled")];
  assert.equal(await warning(alice, sent), `Your 2 open requests to Alice will be cancelled. ${told}`);
  assert.equal(await warning({ ...alice, pending: true }, sent), `Your 2 open requests to Alice cannot be cancelled before they accept: they are forgotten, and could still be paid. ${told}`);
  assert.equal(await warning({ ...alice, card_courier: null }, [ask("a", "open")]), `Your open request to Alice cannot be cancelled: it is forgotten, and could still be paid. ${told}`);
  assert.equal(await warning(alice, [ask("c", "cancelled")]), told);
});

test("real App: a removal that fails shows what it cancelled first, and leaves the page if the contact went all the same", async () => {
  const ask = (hash, state) => ({ contact: 1, contact_name: "Alice", request: hash, hash, address: hash, amount: 5, memo: "", created: 1_800_000_000, state, changed_at: 1_800_000_000 });
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.sent = [ask("a", "open"), ask("b", "open")];
  // The first cancellation is sent and saved, the second cannot be.
  app.wallet.contactBook.remove = async () => {
    app.book.sent = [ask("a", "cancelled"), ask("b", "open")];
    throw new Error("contact 1 was not removed: a request sent to it could not be cancelled (the courier is down); try again");
  };
  try {
    await contactsMode(app);
    await app.click("Alice"); await app.click("Edit Alice");
    await app.click("Remove contact");
    assert.match(app.host.querySelector('[role="status"]').textContent, /Your 2 open requests to Alice will be cancelled/);
    await app.click("Tap again to remove");
    assert.match(app.host.querySelector('[role="alert"]').textContent, /was not removed/);
    assert.match(app.host.textContent, /Cancelled/, "the request cancelled first reads so");
    assert.match(app.host.querySelector('[role="status"]').textContent, /Your open request to Alice will be cancelled/, "the count follows");
    // Saved though the call failed: the next try finds the contact gone.
    app.wallet.contactBook.remove = async () => {
      app.book.contacts = []; app.book.sent = [];
      throw new Error("the wallet could not be saved");
    };
    await app.click("Tap again to remove");
    assert.equal(app.button("Tap again to remove"), undefined, "the page is left");
    assert.equal(app.button("Alice"), undefined);
    assert.deepEqual([...app.host.querySelectorAll('[role="alert"]')].map((el) => el.textContent), ["the wallet could not be saved"], "the list says why, once");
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
    await app.amountKey("5"); await app.click("Done");
    // Another tab restores an older backup of the same words, where contact
    // 1 is Bob, and Ask Alice is pressed before this tab has read it: the
    // wallet refuses it.
    app.replaceCopy();
    app.book.contacts = [{ ...alice, name: "Bob", card: "bob-card" }];
    await app.click("Ask Alice");
    assert.equal(app.contactCalls.some(c => c.name === "sendRequest"), false, "Bob is not asked");
    assert.deepEqual(refusedCalls(app), ["sendRequest"]);
    // Once read, the screen is the other copy's: the card that named Alice
    // is gone, and nothing it held can be asked again.
    await app.emit();
    assert.equal(Boolean(app.button("Ask Alice")), false, "the card is retired with the copy it was read from");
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
    await addContactByPaste(app);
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

test("real App: a backup warning raised after a paused publication leaves Retry publication on show", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const history = app.wallet.getHistory;
  let publicationFailure = "The publisher refused the payment";
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), publicationFailure });
  let backupError = "";
  app.wallet.backupError = () => backupError;
  try {
    await app.activate("wallet-a");
    await app.emit();
    assert.equal(Boolean(app.button("Retry publication")), true);
    // The backup's warning offers nothing to do and cannot be dismissed: it
    // must not take the place of the one recovery action.
    backupError = "the courier could not be reached";
    await app.emit();
    assert.equal(Boolean(app.button("Retry publication")), true, "the newer backup warning does not cover it");
    assert.doesNotMatch(app.host.textContent, /Not backed up/);
    assert.equal(app.host.querySelectorAll('[role="alert"]').length, 1, "one banner");
    // The other stays a tap away, and a second tap comes back round.
    assert.match(app.host.textContent, /1 of 2/);
    const next = app.button("Show the next notice");
    const bannerBody = app.host.querySelector('[role="alert"]').closest(".overflow-y-auto");
    bannerBody.scrollTop = 80;
    next.focus();
    await app.click(next);
    assert.equal(bannerBody.scrollTop, 0, "Next starts the new notice at the top");
    assert.equal(document.activeElement, next, "Next keeps focus when the banner changes");
    assert.equal(bannerBody.contains(next), false, "Next stays outside the scrolling banner");
    assert.match(app.host.textContent, /Not backed up/);
    assert.match(app.host.textContent, /2 of 2/);
    assert.equal(Boolean(app.button("Retry publication")), false);
    assert.equal(app.host.querySelectorAll('[role="alert"]').length, 1, "still one banner");
    await app.click(next);
    assert.equal(document.activeElement, next, "Next keeps focus when cycling back");
    assert.equal(Boolean(app.button("Retry publication")), true);
    // A failure that goes and comes back is raised anew: it shows, though
    // the warning was the one picked before.
    await app.click("Show the next notice");
    assert.match(app.host.textContent, /Not backed up/);
    publicationFailure = null;
    await app.emit();
    assert.equal(Boolean(app.button("Retry publication")), false);
    bannerBody.scrollTop = 80;
    publicationFailure = "The publisher refused the payment";
    await app.emit();
    assert.equal(bannerBody.scrollTop, 0, "a newly prioritized notice starts at the top");
    assert.equal(Boolean(app.button("Retry publication")), true, "the failure raised again shows over the warning picked earlier");
    publicationFailure = null;
    await app.emit();
    assert.equal(Boolean(app.button("Retry publication")), false);
    assert.match(app.host.textContent, /Not backed up/, "the warning shows once nothing else is raised");
    assert.equal(app.button("Show the next notice"), undefined, "nothing to switch to with one banner");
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
    const copies = app.copied.length;
    await app.expand("You asked Alice");
    assert.equal(app.copied.length, copies, "opening the row copies nothing");
    await app.click("Copy the request link");
    assert.equal(app.handedOut.at(-1), "r");
    assert.ok(app.copied.at(-1).endsWith("#pay=r"));
    // Copy works before Alice accepts; Cancel is available once she does.
    assert.equal(app.button("Cancel the request for ₿ 5"), undefined, "the wallet refuses to cancel it while Alice is pending");
    // Alice accepted; the wallet then cannot reach her courier.
    app.book.contacts = [alice];
    app.book.cancelFailure = new Error("courier unreachable");
    await app.emit();
    await app.click("Cancel the request for ₿ 5");
    await tick();
    assert.match(app.host.textContent, /Could not cancel the request/);
    assert.doesNotMatch(app.host.textContent, /Cancelled/);
  } finally { await app.close(); }
});

test("real App: a request alice declined stays in history, greyed, with nothing to open", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  app.book.sent = [{ contact: 1, contact_name: "Alice", request: "r", hash: "938c3cb5353d1ddb71a5061edd4df790a5f6b554652cb47689c2bfeb7bd46fe2", address: "r", amount: 5, memo: "dinner", created: 1_800_000_000, state: "declined", changed_at: 1_800_000_100 }];
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Alice deleted your request/);
    assert.match(app.host.textContent, /Never paid · dinner/);
    assert.equal(app.expandable("Alice deleted your request"), false, "an ended request offers no Remove from history, and so nothing to open");
    assert.equal(app.tappable("Alice deleted your request"), false);
    assert.equal(app.button("Remove from history"), undefined);
    assert.equal(app.metadata.getItem("glass_hidden_requests"), null);
  } finally { await app.close(); }
});

test("real App: a hidden-row marker hides one request two contacts sent per contact, and its payment names neither", async () => {
  // A marker the app data carries (a received request's `id`): Alice's row only.
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_hidden_requests", JSON.stringify(["shared-hash-1"]));
  } });
  const carol = { ...alice, id: 2, name: "Carol", card: "carol-card" };
  app.book.contacts = [alice, carol];
  const record = (contact, contact_name, state) => ({ id: `shared-hash-${contact}`, contact, contact_name, hash: "574229592de97e67832ef64738a816d2f01144ca0ab5b6a60276b7945795f23f", mailbox: "mailbox-of-shared-asks", amount: 5, memo: "lunch", received: 1_800_000_000, state, changed_at: 1_800_000_100 });
  app.book.received = [record(1, "Alice", "dismissed"), record(2, "Carol", "dismissed")];
  try {
    await app.activate("wallet-a");
    assert.doesNotMatch(app.host.textContent, /Alice requests/);
    assert.match(app.host.textContent, /Carol requests/, "Carol's row of the same request stays");
    assert.equal(app.tappable("Carol requests"), false, "a declined request has nothing to open");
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

test("real App: outgoing payments still being sent show each recipient and amount", async () => {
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
    assert.ok(rows.some(text => text.includes("Sending to Alice") && text.includes("-₿ 2")));
    assert.ok(rows.some(text => text.includes("Sending to 1234567890…0987654321") && text.includes("-₿ 3")));
  } finally { await app.close(); }
});

// Activity's filter: the radio named `label` in its "Filter activity" group,
// or, for Pending, named as it reads while something waits on you ("Pending,
// 2 waiting on you").
const activityFilter = (app) => app.host.querySelector('[role="radiogroup"][aria-label="Filter activity"]');
const filterRadio = (app, label) => [...(activityFilter(app)?.querySelectorAll("input") ?? [])]
  .find(input => input.getAttribute("aria-label").split(",")[0] === label);
const chosenFilter = (app) => [...(activityFilter(app)?.querySelectorAll("input") ?? [])].find(input => input.checked)?.getAttribute("aria-label").split(",")[0];
async function filterActivity(app, label) {
  const radio = filterRadio(app, label); assert.ok(radio, `filter ${label}`);
  await act(async () => { radio.click(); await tick(); });
}

// A wallet with one of each: a payment received, a payment sent, a gift and
// a payment link of its own, the payments newest.
async function filterHarness() {
  const secret = "d".repeat(32);
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, created: "2026-11-10T00:00:00.000Z" }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_requests", JSON.stringify([request("own-ask", "OWN PAYMENT LINK")]));
  } });
  const transfers = [
    { id: "1", coin: "in", direction: "INCOMING", counterparty: "someone", amount: 4, status: "COMPLETED", memo: "INCOMING PAYMENT", created: "2026-11-20T00:00:00.000Z" },
    { id: "2", coin: "out", direction: "OUTGOING", counterparty: "payee-x", amount: 3, status: "COMPLETED", memo: "OUTGOING PAYMENT", created: "2026-11-19T00:00:00.000Z" },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null });
  await app.activate("wallet-a");
  await app.emit();
  return app;
}
const listed = (app) => ["INCOMING PAYMENT", "OUTGOING PAYMENT", "Gift", "OWN PAYMENT LINK"].filter(text => app.host.textContent.includes(text));

test("real App: Activity's filter lists all, sent, received or pending, with a line where one leaves nothing", async () => {
  const app = await filterHarness();
  try {
    await app.click("Activity");
    assert.ok(activityFilter(app), "the filter row heads Activity");
    assert.equal(chosenFilter(app), "All", "All by default");
    assert.deepEqual(listed(app), ["INCOMING PAYMENT", "OUTGOING PAYMENT", "Gift", "OWN PAYMENT LINK"]);
    await filterActivity(app, "Sent");
    assert.deepEqual(listed(app), ["OUTGOING PAYMENT", "Gift"], "payments and gifts sent");
    await filterActivity(app, "Received");
    assert.deepEqual(listed(app), ["INCOMING PAYMENT"]);
    await filterActivity(app, "Pending");
    assert.deepEqual(listed(app), ["OWN PAYMENT LINK"], "the wallet's own payment link, open");
    assert.match(app.host.textContent, /Waiting on others/);
    assert.doesNotMatch(app.host.textContent, /Waiting on you|Nothing pending/);
    // The choice lasts across tabs.
    await app.click("Contacts");
    await app.click("Activity");
    assert.equal(chosenFilter(app), "Pending");
    assert.deepEqual(listed(app), ["OWN PAYMENT LINK"]);
    await filterActivity(app, "All");
    assert.deepEqual(listed(app), ["INCOMING PAYMENT", "OUTGOING PAYMENT", "Gift", "OWN PAYMENT LINK"]);
  } finally { await app.close(); }
});

test("real App: a filter that leaves nothing says so", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const transfers = [{ id: "1", coin: "in", direction: "INCOMING", counterparty: "someone", amount: 4, status: "COMPLETED", memo: "INCOMING PAYMENT", created: "2026-11-20T00:00:00.000Z" }];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    for (const [label, line] of [["Sent", "No sent payments yet"], ["Pending", "Nothing pending"]]) {
      await filterActivity(app, label);
      assert.match(app.host.textContent, new RegExp(line));
      assert.doesNotMatch(app.host.textContent, /INCOMING PAYMENT/);
      assert.ok(typeFilter(app), `a type filter under ${label}, though nothing is listed there`);
    }
    // A type ticked that lists nothing says so, by its name.
    await filterActivity(app, "Received");
    await chooseType(app, "X tips");
    await closeTypes(app);
    assert.match(app.host.textContent, /Nothing received under X tips/);
    assert.doesNotMatch(app.host.textContent, /INCOMING PAYMENT/);
    await clearType(app, "X tips");
    await filterActivity(app, "Received");
    assert.match(app.host.textContent, /INCOMING PAYMENT/);
    assert.doesNotMatch(app.host.textContent, /No (sent|received) payments yet|Nothing pending/);
  } finally { await app.close(); }
});

// Activity's type filter: its Filter button, the menu it opens (inline,
// under the harness's Popover, which a second tap on its trigger closes),
// and the types chosen, as Filter names them.
const typeFilter = (app) => app.host.querySelector('button[aria-haspopup="menu"][aria-label^="Filter by type"]');
const typeMenu = (app) => app.host.querySelector('[role="menu"][aria-label="Filter by type"]');
const typeItems = (app) => [...(typeMenu(app)?.querySelectorAll('[role="menuitemcheckbox"]') ?? [])];
// The types chosen, as Filter's accessible name lists them.
const typeTags = (app) => { const label = typeFilter(app)?.getAttribute("aria-label") ?? ""; return label.startsWith("Filter by type: ") ? label.slice("Filter by type: ".length).split(", ") : []; };
// Untick one type from the menu, and close it.
async function clearType(app, label) { await chooseType(app, label); await closeTypes(app); }
const tickedTypes = (app) => typeItems(app).filter(item => item.getAttribute("aria-checked") === "true").map(item => item.textContent);
async function toggleTypes(app) {
  const button = typeFilter(app); assert.ok(button, "type filter");
  await act(async () => { button.click(); await tick(); });
}
async function openTypes(app) {
  if (!typeMenu(app)) await toggleTypes(app);
  assert.ok(typeMenu(app), "the type menu opens");
}
async function closeTypes(app) {
  if (typeMenu(app)) await toggleTypes(app);
  assert.equal(typeMenu(app), null, "the type menu closes");
}
// The types the menu offers, All types first.
async function typeNames(app) {
  await openTypes(app);
  const names = typeItems(app).map(item => item.textContent);
  await closeTypes(app);
  return names;
}
// Tick a type on or off; the menu stays open.
async function chooseType(app, label) {
  await openTypes(app);
  const item = typeItems(app).find(entry => entry.textContent === label); assert.ok(item, `type ${label}`);
  await act(async () => { item.click(); await tick(); });
}

test("real App: a row opened under one segment is closed under the next, and when coming back", async () => {
  const app = await filterHarness();
  const row = () => [...app.host.querySelectorAll("button[aria-expanded]")].find(b => b.textContent.includes("OUTGOING PAYMENT"));
  try {
    await app.click("Activity");
    await app.expand("OUTGOING PAYMENT");
    assert.equal(row().getAttribute("aria-expanded"), "true", "opened under All");
    await filterActivity(app, "Sent");
    assert.equal(row().getAttribute("aria-expanded"), "false", "closed under Sent, which lists it too");
    await filterActivity(app, "All");
    assert.equal(row().getAttribute("aria-expanded"), "false", "and still closed back under All");
  } finally { await app.close(); }
});

test("real App: Sent and Received offer a type filter with rows, and the search narrows the segment shown", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const at = (day) => `2026-11-${day}T00:00:00.000Z`;
  const transfers = [
    { id: "1", coin: "a", direction: "OUTGOING", status: "COMPLETED", amount: 2500, payee: alice.id, payAgainTo: alice.id, counterparty: alice.card, memo: "LUNCH", created: at(20) },
    { id: "2", coin: "b", direction: "OUTGOING", status: "COMPLETED", amount: 7, counterparty: "zz-plain-address", memo: "PLAIN", created: at(19) },
    { id: "3", coin: "c", direction: "INCOMING", status: "COMPLETED", amount: 4, counterparty: "mine", memo: "INCOMING", created: at(18) },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    assert.ok(!typeFilter(app), "no type filter under All");
    await filterActivity(app, "Sent");
    assert.match(typeFilter(app).textContent, /^Filter$/);
    assert.equal(typeFilter(app).getAttribute("aria-expanded"), "false");
    assert.deepEqual(typeTags(app), [], "no tag while every type shows");
    await openTypes(app);
    assert.equal(typeFilter(app).getAttribute("aria-expanded"), "true");
    assert.deepEqual(typeItems(app).map(item => item.textContent), ["All types", "Contacts", "Requests", "Gifts", "X tips", "Other"], "every type, with rows or none");
    assert.deepEqual(tickedTypes(app), ["All types"], "All types ticked");
    await chooseType(app, "Contacts");
    assert.ok(typeMenu(app), "a tick leaves the menu open");
    assert.deepEqual(tickedTypes(app), ["Contacts"]);
    assert.deepEqual(typeTags(app), ["Contacts"], "a tag for the type chosen");
    assert.ok(typeFilter(app), "Filter stays, to add more");
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /LUNCH/);
    // A second type: the rows of either.
    await chooseType(app, "Other");
    assert.deepEqual(tickedTypes(app), ["Contacts", "Other"]);
    assert.deepEqual(typeTags(app), ["Contacts", "Other"], "a tag each");
    assert.equal(rows().length, 2);
    // Ticked again, a type is taken off.
    await chooseType(app, "Contacts");
    assert.deepEqual(typeTags(app), ["Other"]);
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /PLAIN/);
    // All types clears every choice.
    await chooseType(app, "Contacts");
    await chooseType(app, "All types");
    assert.deepEqual(tickedTypes(app), ["All types"]);
    assert.deepEqual(typeTags(app), []);
    assert.equal(rows().length, 2);
    await closeTypes(app);
    // Unticking a type clears it alone.
    await chooseType(app, "Contacts");
    await chooseType(app, "Other");
    await closeTypes(app);
    // Filter counts the types chosen, and its menu's Clear all clears them and closes it.
    assert.match(typeFilter(app).textContent, /Filter · 2/);
    await openTypes(app);
    assert.ok([...app.host.querySelectorAll("button")].find(b => b.textContent === "Clear all"), "Clear all while types are chosen");
    await app.click("Clear all");
    assert.equal(typeMenu(app), null, "Clear all closes the menu");
    assert.deepEqual(typeTags(app), []);
    assert.equal(typeFilter(app).textContent.trim(), "Filter", "no count with none chosen");
    await openTypes(app);
    assert.ok(![...app.host.querySelectorAll("button")].find(b => b.textContent === "Clear all"), "no Clear all with none chosen");
    await closeTypes(app);
    assert.equal(rows().length, 2);
    await chooseType(app, "Contacts");
    await chooseType(app, "Other");
    await closeTypes(app);
    await clearType(app, "Contacts");
    assert.deepEqual(typeTags(app), ["Other"]);
    assert.match(typeFilter(app).textContent, /Filter · 1/);
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /PLAIN/);
    await clearType(app, "Other");
    assert.deepEqual(typeTags(app), [], "the last × shows every type again");
    assert.equal(rows().length, 2);
    await chooseType(app, "Other");
    await closeTypes(app);
    await filterActivity(app, "Received");
    assert.deepEqual(typeTags(app), [], "a new segment starts with every type");
    assert.deepEqual(await typeNames(app), ["All types", "Contacts", "Requests", "Gifts", "X tips", "Other"]);
    await filterActivity(app, "Sent");
    assert.deepEqual(typeTags(app), [], "and so does a return to Sent");
    // The search narrows the segment on show.
    await filterActivity(app, "Sent");
    await app.click("Search activity");
    await app.fill("Search activity", "alice");
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /LUNCH/);
    await app.fill("Search activity", "2,5");
    assert.match(rows().join(), /LUNCH/, "an amount by its leading digits");
    await app.fill("Search activity", "zz-pl");
    assert.match(rows().join(), /PLAIN/, "an address by its start");
    await app.fill("Search activity", "incoming");
    assert.match(app.host.textContent, /No activity matches “incoming”/, "Received's row is not searched under Sent");
    await app.click("Close search");
    assert.equal(app.host.querySelector('input[aria-label="Search activity"]'), null);
    assert.equal(rows().length, 2, "closing clears the search");
  } finally { await app.close(); }
});

// A payment a contact told this wallet it made (`payer`, the wallet's) reads
// Received from that contact, on Home and in Activity, is under Contacts and
// found by the contact's name; an untold one, and one whose payer is no
// longer a contact, read Received (web/README.md, Activity).
test("real App: a told payment reads Received from its payer, under Contacts and by search", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const at = (day) => `2026-11-${day}T00:00:00.000Z`;
  const transfers = [
    { id: "1", coin: "a", direction: "INCOMING", status: "COMPLETED", amount: 4, counterparty: "mine-1", payer: alice.id, memo: "TOLD", created: at(20) },
    { id: "2", coin: "b", direction: "INCOMING", status: "COMPLETED", amount: 3, counterparty: "mine-2", payer: null, memo: "UNTOLD", created: at(19) },
    { id: "3", coin: "c", direction: "INCOMING", status: "COMPLETED", amount: 2, counterparty: "mine-3", payer: 7, memo: "REMOVED", created: at(18) },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
  const row = (memo) => rows().find(text => text.includes(memo));
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Received from Alice/, "Home's recent list names the payer");
    await app.click("Activity");
    assert.match(row("TOLD"), /Received from Alice/);
    assert.doesNotMatch(row("UNTOLD"), /from/);
    assert.doesNotMatch(row("REMOVED"), /from/, "a payer no longer a contact is named nowhere");
    await filterActivity(app, "Received");
    await chooseType(app, "Contacts");
    await closeTypes(app);
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /TOLD/, "under Contacts");
    await chooseType(app, "Contacts");
    await closeTypes(app);
    await app.click("Search activity");
    await app.fill("Search activity", "alice");
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /TOLD/, "found by its payer's name");
  } finally { await app.close(); }
});

// A payment to one of this wallet's own requests whose payer the wallet
// names (`payer`: the contact that told it it paid) reads
// Request paid by that contact, on Home and in Activity, is under Contacts
// and found by the contact's name; once the contact is removed it reads
// Request paid (web/README.md, Activity).
test("real App: a paid request of this wallet's own reads Request paid by its told payer", async () => {
  const { paid: _paid, ...asked } = { ...request("asked-request", "LUNCH", 7), address: "asked-request" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a"); metadata.setItem("glass_requests", JSON.stringify([asked]));
  } });
  app.book.contacts = [alice];
  app.wallet.requestStatusOf = (r) => (r === asked.request ? { received: 7, payments: [{ id: 1, amount: 7 }], pending: 0, status: "paid" } : { received: 0, payments: [], pending: 0, status: "open" });
  let payer = alice.id;
  app.wallet.getHistory = async () => ({ transfers: [{ id: "1", coin: "a", direction: "INCOMING", status: "COMPLETED", amount: 7, counterparty: "asked-request", payer, created: "2026-11-20T00:00:00.000Z" }], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Request paid by Alice/, "Home's recent list names the payer");
    await app.click("Activity");
    assert.equal(rows().length, 1, "one row: the request is its payment's");
    assert.match(rows()[0], /Request paid by Alice/);
    await filterActivity(app, "Received");
    await chooseType(app, "Contacts");
    await closeTypes(app);
    assert.equal(rows().length, 1, "under Contacts");
    assert.match(rows()[0], /Request paid by Alice/);
    await chooseType(app, "Contacts");
    await closeTypes(app);
    await app.click("Search activity");
    await app.fill("Search activity", "alice");
    assert.equal(rows().length, 1, "found by its payer's name");
    await app.click("Close search");
    // The contact removed, the wallet names nobody.
    payer = null;
    app.book.contacts = [];
    await app.emit();
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /Request paid/);
    assert.doesNotMatch(rows()[0], /by|Alice/);
  } finally { await app.close(); }
});

// Saving a contact from a payment's Add as contact shows the Contacts tab's
// list; × on the form instead returns to Activity (web/README.md).
test("real App: a contact saved from Add as contact lands on Contacts, and × returns to Activity", async () => {
  for (const save of [true, false]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    const payment = { id: "7", coin: "c".repeat(64), direction: "INCOMING", status: "COMPLETED", counterparty: "mine", amount: 5, created: "2026-01-03T00:00:00.000Z", payerCard: "tscsv1payer" };
    app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    try {
      await app.activate("wallet-a");
      await app.click("Activity");
      await app.expand("Received");
      await app.click("Add as contact");
      if (save) {
        await app.fill("Name", "Payer");
        await app.click("Add");
        await app.settle(() => {});
        assert.equal(app.host.querySelector("h1").textContent, "Contacts", "on the Contacts tab");
        assert.match(app.host.textContent, /Your contacts/, "its list");
        assert.match(app.host.textContent, /Payer/, "with the contact saved");
        assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "the form is closed");
      } else {
        await app.click("Close contact details");
        assert.equal(app.contactCalls.find(c => c.name === "add"), undefined, "nothing saved");
        assert.equal(app.host.querySelector("h1").textContent, "Activity", "back on Activity");
        assert.ok(app.button("Search activity"), "its history");
      }
    } finally { await app.close(); }
  }
});

// From Home's recent list, Add as contact opens Add contact on the Contacts
// tab with the card in place; saved, the Contacts list shows; × returns to
// Home (web/README.md).
// A save that answers after its form was closed, and another opened, leaves
// the newer form as it is.
test("real App: a contact saved after its form was left does not close a newer form", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const payment = { id: "7", coin: "c".repeat(64), direction: "INCOMING", status: "COMPLETED", counterparty: "mine", amount: 5, created: "2026-01-03T00:00:00.000Z", payerCard: "tscsv1payer" };
  app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const add = app.wallet.contactBook.add;
  let finish;
  app.wallet.contactBook.add = (...args) => new Promise(resolve => { finish = () => resolve(add(...args)); });
  try {
    await app.activate("wallet-a");
    await app.click("Activity");
    await app.expand("Received");
    await app.click("Add as contact");
    await app.fill("Name", "Payer");
    await app.click("Add");
    await app.click("Close contact details");
    await app.click("Contacts");
    await app.click("Add contact");
    await app.fill("Name", "Newer");
    await app.settle(() => finish());
    await app.settle(() => {});
    const field = app.host.querySelector('input[aria-label="Name"]');
    assert.ok(field, "the newer form stays open");
    assert.equal(field.value, "Newer", "with what was typed in it");
  } finally { await app.close(); }
});

test("real App: Add as contact on Home opens Add contact with the card, and × returns to Home", async () => {
  for (const save of [true, false]) {
    const app = await harness({ initiallyActive: "wallet-a", openActivity: false });
    const payment = { id: "7", coin: "c".repeat(64), direction: "INCOMING", status: "COMPLETED", counterparty: "mine", amount: 5, created: "2026-01-03T00:00:00.000Z", payerCard: "tscsv1payer" };
    app.wallet.getHistory = async () => ({ transfers: [payment], requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    try {
      await app.activate("wallet-a");
      await app.click("Home");
      assert.ok(app.button("View activity"), "on Home");
      await app.expand("Received");
      await app.click("Add as contact");
      await app.settle(() => {});
      const field = app.host.querySelector('input[aria-label="Name"]');
      assert.ok(field, "Add contact is open");
      assert.match(app.host.textContent, /Add contact/);
      assert.ok([...app.host.querySelectorAll("textarea")].some(t => t.value === "tscsv1payer"), "with the card in place");
      if (save) {
        await app.fill("Name", "Payer");
        await app.click("Add");
        await app.settle(() => {});
        assert.equal(JSON.stringify(app.contactCalls.find(c => c.name === "add").args), '["Payer","tscsv1payer"]');
        assert.equal(app.host.querySelector("h1").textContent, "Contacts", "on the Contacts tab");
        assert.match(app.host.textContent, /Your contacts/);
        assert.equal(app.host.querySelector('input[aria-label="Name"]'), null, "the form is closed");
      } else {
        await app.click("Close contact details");
        assert.equal(app.contactCalls.find(c => c.name === "add"), undefined, "nothing saved");
        assert.ok(app.button("View activity"), "back on Home");
        assert.equal(app.host.querySelector('input[aria-label="Name"]'), null);
      }
    } finally { await app.close(); }
  }
});

test("real App: a paid request stays listed beside its payment, under Sent or Received, and Requests lists both", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const at = (day) => `2026-11-${day}T00:00:00.000Z`;
  const seconds = (day) => Date.parse(at(day)) / 1000;
  // Alice's request, which this wallet paid; a request an introduction
  // carried, paid and kept once its introduction was dismissed; this
  // wallet's request to Alice, which she paid; and a plain payment.
  app.book.received = [{ id: fromAlice.id, contact: 1, contact_name: "Alice", hash: fromAlice.hash, mailbox: "alice-mailbox", amount: 5, memo: "LUNCH", received: seconds(10), state: "paid", changed_at: seconds(11) }];
  app.book.sent = [{ contact: 1, contact_name: "Alice", ...sentToAlice, address: "asked-of-alice", memo: "DINNER", created: seconds(12), state: "paid", changed_at: seconds(13) }];
  app.book.paidIntroduced = [{ card: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", hash: "c0ffee", mailbox: "coffee-mailbox", amount: 3, memo: "COFFEE", timestamp: seconds(14), paid_at: seconds(15), payments: [2] }];
  const transfers = [
    { id: "4", coin: "d", direction: "OUTGOING", status: "COMPLETED", amount: 9, counterparty: "zz-plain-address", memo: "PLAIN", created: at(20) },
    { id: "3", coin: "c", direction: "INCOMING", status: "COMPLETED", amount: 6, counterparty: "asked-of-alice", created: at(19) },
    { id: "2", coin: "b", direction: "OUTGOING", status: "COMPLETED", amount: 3, counterparty: "pays-coffee", recipientMailbox: "coffee-mailbox", created: at(18) },
    { id: "1", coin: "a", direction: "OUTGOING", status: "COMPLETED", amount: 5, payee: alice.id, counterparty: "pays-alice", recipientMailbox: "alice-mailbox", created: at(17) },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: [], paidIntroduced: app.book.paidIntroduced, sentRequests: app.book.sent, receivedRequests: app.book.received, publicationFailure: null });
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent);
  const titled = (text) => rows().filter(row => row.includes(text));
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await filterActivity(app, "Sent");
    // Four rows: the plain payment, the two payments that paid requests, and
    // each paid request's own row, Paid, with nothing to do.
    assert.equal(rows().length, 5);
    assert.match(titled("Alice requests")[0], /LUNCH.*Paid/);
    assert.match(titled("COFFEE").find(row => row.includes("Payment request")), /Paid/);
    assert.equal(titled("DINNER").length, 0, "the request Alice paid is Received's");
    assert.deepEqual(await typeNames(app), ["All types", "Contacts", "Requests", "Gifts", "X tips", "Other"]);
    await chooseType(app, "Requests");
    assert.equal(rows().length, 4, "both paid requests and both payments that paid them");
    assert.equal(titled("PLAIN").length, 0);
    await chooseType(app, "Requests");
    await chooseType(app, "Contacts");
    // Alice's request and its payment are under Contacts too.
    assert.equal(rows().length, 2);
    assert.ok(titled("Alice requests").length && titled("Paid Alice's request").length, rows().join(" | "));
    await closeTypes(app);
    await clearType(app, "Contacts");
    // Opened, a paid request has no Pay or Decline, and names its payment.
    await app.expand("COFFEE");
    assert.match(app.host.textContent, /Paid by your payment of/);
    assert.equal(app.host.querySelector('button[aria-label="Pay this request"]'), null);
    await filterActivity(app, "Received");
    assert.equal(titled("You asked Alice").length, 1, "this wallet's request, which Alice paid");
    assert.match(titled("You asked Alice")[0], /DINNER.*Paid/);
    assert.deepEqual(await typeNames(app), ["All types", "Contacts", "Requests", "Gifts", "X tips", "Other"]);
    await chooseType(app, "Requests");
    assert.equal(rows().length, 2, "the request and the payment in that paid it");
    await filterActivity(app, "Pending");
    assert.match(app.host.textContent, /Nothing pending/, "a paid request waits on no one");
    await filterActivity(app, "All");
    assert.ok(titled("COFFEE").length && titled("Alice requests").length && titled("You asked Alice").length);
  } finally { await app.close(); }
});

test("real App: a paid request names no payment unless one alone paid it and it is listed", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  const at = (day) => `2026-11-${day}T00:00:00.000Z`;
  const seconds = (day) => Date.parse(at(day)) / 1000;
  // Paid by payment 2, of 3, no longer listed; a later payment of 12 to the
  // same mailbox, listed, is not the one that paid it.
  const paid = { card: "7ae2344dc7acd77044bf683ca830988770965d61a8dadbb9b40dc5fa5c6bcf3e", hash: "c0ffee", mailbox: "coffee-mailbox", amount: 3, memo: "COFFEE", timestamp: seconds(14), paid_at: seconds(15) };
  const transfers = [
    { id: "5", coin: "e", direction: "OUTGOING", status: "COMPLETED", amount: 12, counterparty: "pays-coffee", recipientMailbox: "coffee-mailbox", created: at(20) },
  ];
  app.book.paidIntroduced = [{ ...paid, payments: [2, 5] }];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], paidIntroduced: app.book.paidIntroduced, sentRequests: [], receivedRequests: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await filterActivity(app, "Sent");
    // A paid request with no payment to name has nothing to show opened.
    assert.match(app.host.textContent, /COFFEE/);
    assert.equal(app.expandable("COFFEE"), false, "two payments to its mailbox: none named");
    // One payment alone paid it, but it is not listed: none is named either.
    app.book.paidIntroduced = [{ ...paid, payments: [2] }];
    await app.emit();
    assert.match(app.host.textContent, /COFFEE/);
    assert.equal(app.expandable("COFFEE"), false, "the one payment is not listed");
    // Listed, the one payment is named.
    app.book.paidIntroduced = [{ ...paid, payments: [5] }];
    await app.emit();
    await app.expand("COFFEE");
    assert.match(app.host.textContent, /Paid by your payment of/);
  } finally { await app.close(); }
});

test("real App: the search finds a request sent to a contact by the start of its address", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  app.book.sent = [{ contact: 1, contact_name: "Alice", ...sentToAlice, address: "zz-asked-of-alice", created: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await app.click("Search activity");
    await app.fill("Search activity", "zz-asked");
    assert.match(app.host.textContent, /You asked Alice/, "its address, from its start");
    await app.fill("Search activity", "asked-of");
    assert.match(app.host.textContent, /No activity matches “asked-of”/, "not from the middle");
  } finally { await app.close(); }
});

test("real App: the search finds a request a contact sent by the start of its address or of its mailbox", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.requested = [{ ...fromAlice, address: "zz-alice-pays-here" }];
  app.book.received = [{ id: fromAlice.id, contact: 1, contact_name: "Alice", hash: fromAlice.hash, mailbox: "yy-alice-mailbox", amount: 5, memo: "lunch", received: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await app.click("Search activity");
    for (const typed of ["zz-alice", "yy-alice"]) {
      await app.fill("Search activity", typed);
      assert.match(app.host.textContent, /Alice requests/, `found by ${typed}`);
    }
    await app.fill("Search activity", "alice-pays");
    assert.match(app.host.textContent, /No activity matches “alice-pays”/, "not from the middle");
  } finally { await app.close(); }
});

test("real App: the search finds an introduced request by the start of the mailbox it pays, as by its card's", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.introductions = introducedBy([asking({ mailbox: "zz-request-mailbox" })]);
  try {
    await app.activate("wallet-a");
    await app.click("Activity");
    await app.click("Search activity");
    for (const typed of ["zz-request", "7ae2344d"]) {
      await app.fill("Search activity", typed);
      assert.match(app.host.textContent, /lunch/, `found by ${typed}`);
    }
    await app.fill("Search activity", "request-mailbox");
    assert.match(app.host.textContent, /No activity matches “request-mailbox”/, "not from the middle");
  } finally { await app.close(); }
});

test("real App: Pending lists what waits on you, then on others, and Activity's tab counts what waits on you", async () => {
  const payment = { id: "q-one", address: "payee-address", amount: 5, created: "2026-11-14T00:00:00.000Z" };
  const app = await harness({ initiallyActive: "wallet-a", seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([payment]));
  } });
  app.book.contacts = [alice]; app.book.requested = [fromAlice];
  app.book.sent = [{ contact: 1, contact_name: "Alice", ...sentToAlice, address: "sent-to-alice", created: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
  app.book.received = [
    { id: fromAlice.id, contact: 1, contact_name: "Alice", hash: fromAlice.hash, mailbox: "mailbox-of-alice-asks", amount: 5, memo: "lunch", received: 1_800_000_000, state: "open", changed_at: 1_800_000_000 },
    { id: "taken-back-1", contact: 1, contact_name: "Alice", hash: "taken-back", mailbox: "mailbox-of-alice-taxi", amount: 3, memo: "taxi", received: 1_800_000_000, state: "cancelled", changed_at: 1_800_000_000 },
  ];
  const transfers = [
    { id: "incoming-c", coin: "c", direction: "INCOMING", status: "PRECONFIRMED", amount: 4, counterparty: "mine", memo: "Not yet in balance", created: "2026-11-21T00:00:00.000Z" },
    { id: "9", coin: "d", direction: "INCOMING", status: "COMPLETED", amount: 6, counterparty: "mine", memo: "SETTLED", created: "2026-11-20T00:00:00.000Z" },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: app.book.requested, sentRequests: app.book.sent, receivedRequests: app.book.received, contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const badge = () => [...app.host.querySelectorAll("nav button")].find(button => button.textContent === "Activity")?.getAttribute("data-badge") ?? null;
  const order = () => [...app.host.querySelectorAll("li")].map(row => row.textContent)
    .map(text => /Waiting on you|Waiting on others|Queued payment|Alice requests|You asked Alice|Alice deleted|Preconfirmed|SETTLED/.exec(text)?.[0] ?? text);
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(badge(), "2", "the queued payment and Alice's open request");
    await app.click("Activity");
    assert.equal(filterRadio(app, "Pending").getAttribute("aria-label"), "Pending, 2 waiting on you", "Pending's tab says what waits on you");
    assert.ok(filterRadio(app, "Pending").hasAttribute("data-dot"), "with a dot");
    assert.ok(order().includes("Alice deleted"), "a closed request stays under All");
    assert.equal(app.button("Send ₿ 5 again"), undefined, "no pill on a row in All");
    assert.equal(app.button("Decline this request"), undefined, "nor Decline on a closed row in All");
    assert.equal(amountHidden(app, "Alice requests"), false, "a request's amount shows in All");
    await filterActivity(app, "Pending");
    assert.deepEqual(order(), ["Waiting on you", "Queued payment", "Alice requests", "Waiting on others", "You asked Alice", "Preconfirmed"], "each group in Activity's order");
    // The queued payment shows its pill, unopened, outside the row's tap
    // target, under its amount; Alice's request reads as any row, its
    // Pay and Decline in the opened row alone.
    const pill = app.button("Send ₿ 5 again"); assert.ok(pill, "Send again on its row");
    assert.equal(pill.closest("button[aria-expanded]"), null, "no button within the row's button");
    assert.equal(pill.textContent, "Send again");
    assert.equal(amountHidden(app, "Queued payment"), false, "the queued payment's amount stays");
    assert.equal(app.button("Pay this request"), undefined, "no Pay on the closed request");
    assert.equal(app.button("Decline this request"), undefined, "nor Decline");
    assert.equal(amountHidden(app, "Alice requests"), false, "the closed request shows its amount");
    assert.equal(app.host.querySelectorAll("li button:not([aria-expanded])").length, 1, "the queued payment's pill is the one button outside the rows");
    // Waiting on others: its heading a section of its own, its rows' title and meta line grey.
    const others = [...app.host.querySelectorAll("li")].find(li => li.textContent === "Waiting on others");
    assert.ok(others.querySelector("h2 svg"), "a clock before Waiting on others");
    assert.match(others.className, /border-t/, "with a hairline above it");
    const you = [...app.host.querySelectorAll("li")].find(li => li.textContent === "Waiting on you");
    assert.equal(you.querySelector("svg"), null, "no clock before Waiting on you");
    assert.doesNotMatch(you.className, /border-t/);
    const lines = (text) => [...[...app.host.querySelectorAll("button[aria-expanded]")].find(b => b.textContent.includes(text)).querySelector(".min-w-0.flex-1").children];
    for (const line of lines("You asked Alice")) assert.match(line.className, /text-black\/55/, "a row waiting on others reads grey");
    for (const line of lines("Alice requests")) assert.doesNotMatch(line.className, /text-black\/55/, "a row waiting on you does not");
    // Opened, the request shows its own actions.
    await app.expand("Alice requests");
    assert.ok(app.button("Decline this request"), "Decline in the opened row");
    assert.ok(app.button("Pay this request"), "and Pay");
    assert.equal(amountHidden(app, "Alice requests"), false, "and the amount is still there");
    await app.expand("Alice requests");
    assert.equal(app.button("Decline this request"), undefined, "closed, it has none again");
    const alices = () => [...app.host.querySelectorAll("button[aria-expanded]")].find(b => b.textContent.includes("Alice requests"));
    await filterActivity(app, "Received");
    assert.ok(order().includes("Preconfirmed"), "a pending payment is in its segment too");
    assert.ok(!order().includes("Alice requests") && !order().includes("Alice deleted"), "requests are in no payment segment");
    // Alice's request declined from the opened row: nothing of it waits on you any more.
    await filterActivity(app, "Pending");
    await app.expand("Alice requests");
    await app.click("Decline this request");
    assert.equal(badge(), "1", "the badge follows the list");
    assert.equal(filterRadio(app, "Pending").getAttribute("aria-label"), "Pending, 1 waiting on you", "and so does Pending's tab");
    assert.deepEqual(order().filter(text => text.startsWith("Waiting")), ["Waiting on you", "Waiting on others"]);
    assert.ok(!alices(), "the declined request leaves Pending");
    // The queued payment sent from its pill: nothing waits on you, and Pending's dot goes.
    await app.click("Send ₿ 5 again");
    await app.click("Slide to send"); await app.click("Activity");
    assert.equal(badge(), null, "no count at zero");
    assert.equal(filterRadio(app, "Pending").getAttribute("aria-label"), "Pending", "Pending's tab reads as itself");
    assert.equal(filterRadio(app, "Pending").hasAttribute("data-dot"), false, "with no dot");
  } finally { await app.close(); }
});

test("real App: a type ticked under Pending stays once its last row settles, saying so, and lists a new row of it", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice]; app.book.requested = [fromAlice];
  const record = (id, hash, memo) => ({ id, contact: 1, contact_name: "Alice", hash, mailbox: `mailbox-${id}`, amount: 5, memo, received: 1_800_000_000, state: "open", changed_at: 1_800_000_000 });
  app.book.received = [record(fromAlice.id, fromAlice.hash, "lunch")];
  const transfers = [{ id: "incoming-c", coin: "c", direction: "INCOMING", status: "PRECONFIRMED", amount: 4, counterparty: "mine", memo: "NOT YET IN BALANCE", created: "2026-11-21T00:00:00.000Z" }];
  app.wallet.getHistory = async () => ({ transfers, requested: app.book.requested, sentRequests: [], receivedRequests: app.book.received, contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const rows = () => [...app.host.querySelectorAll("li")].map(row => row.textContent).filter(text => !text.startsWith("Waiting"));
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await filterActivity(app, "Pending");
    await chooseType(app, "Contacts");
    await closeTypes(app);
    assert.deepEqual(typeTags(app), ["Contacts"]);
    assert.equal(rows().length, 1);
    assert.match(rows()[0], /Alice requests/);
    // Alice's request declined: the last contact row leaves Pending.
    await app.expand("Alice requests");
    await app.click("Decline this request");
    assert.deepEqual(typeTags(app), ["Contacts"], "its tag stays");
    assert.equal(rows().length, 0);
    assert.match(app.host.textContent, /Nothing pending under Contacts/);
    // A new request from Alice: no filter comes back.
    const again = { ...fromAlice, id: "asked-hash-2", hash: "f".repeat(64), request: "alice-asks-again", memo: "taxi" };
    app.book.requested = [again];
    app.book.received = [...app.book.received, record(again.id, again.hash, "taxi")];
    await app.emit();
    assert.deepEqual(typeTags(app), ["Contacts"]);
    assert.equal(rows().length, 1, "the new request shows under the type still ticked");
    assert.match(rows()[0], /taxi|TAXI|Alice requests/);
  } finally { await app.close(); }
});

test("real App: a request's closed row under Pending carries no buttons: Pay and Decline or Dismiss are its opened row's", async () => {
  for (const kind of ["contact", "introduction"]) {
    const app = await harness({ initiallyActive: "wallet-a" });
    if (kind === "contact") {
      app.book.contacts = [alice]; app.book.requested = [fromAlice];
      app.book.received = [{ id: fromAlice.id, contact: 1, contact_name: "Alice", hash: fromAlice.hash, mailbox: "mailbox-of-alice-asks", amount: 5, memo: "lunch", received: 1_800_000_000, state: "open", changed_at: 1_800_000_000 }];
      app.wallet.getHistory = async () => ({ transfers: [], requested: app.book.requested, sentRequests: [], receivedRequests: app.book.received, contacts: app.book.contacts, introductions: [], publicationFailure: null });
    } else app.book.introductions = introducedBy([asking()]);
    const title = kind === "contact" ? "Alice requests" : "Payment request";
    const turnDown = kind === "contact" ? "Decline this request" : "Dismiss this request";
    const row = () => [...app.host.querySelectorAll("button[aria-expanded]")].find(b => b.textContent.includes(title));
    try {
      await app.activate("wallet-a"); await app.emit();
      await app.click("Activity");
      await filterActivity(app, "Pending");
      assert.equal(row().getAttribute("aria-expanded"), "false");
      assert.equal(row().closest("li").querySelectorAll("button:not([aria-expanded])").length, 0, `${kind}: no button beside the closed row`);
      assert.equal(amountHidden(app, title), false, "its amount where every row shows it");
      await app.expand(title);
      assert.ok(app.button(turnDown), `${turnDown} in the opened row`);
      await app.click("Pay this request");
      assert.equal(app.host.querySelector("h1")?.textContent, "Send", "Pay opens Send");
    } finally { await app.close(); }
  }
});

test("real App: Home's recent activity is never filtered and has no filter row", async () => {
  const app = await filterHarness();
  try {
    await app.click("Activity");
    await filterActivity(app, "Pending");
    await app.click("Home");
    assert.equal(activityFilter(app), null, "no filter row on Home");
    assert.deepEqual(listed(app), ["INCOMING PAYMENT", "OUTGOING PAYMENT", "OWN PAYMENT LINK"], "the three latest rows, whatever Activity's filter");
    await app.click("View activity");
    assert.equal(chosenFilter(app), "Pending", "opened from Home, Activity keeps its filter");
  } finally { await app.close(); }
});

test("real App: Home and Activity show inline actions for one transaction at a time", async () => {
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false });
  app.book.contacts = [alice];
  const transfers = [
    {
      id: "sent", coin: "out", direction: "OUTGOING", status: "COMPLETED", amount: 3,
      counterparty: alice.card, payee: alice.id, payAgainTo: alice.id, courier: "https://courier.test",
      nullifier: "a".repeat(64), memo: "SETTLED PAYMENT", created: "2026-11-20T00:00:00.000Z",
    },
    {
      id: "received", coin: "in", direction: "INCOMING", status: "COMPLETED", amount: 4,
      anchor: "b".repeat(64), memo: "RECEIVED PAYMENT", created: "2026-11-19T00:00:00.000Z",
    },
  ];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const groups = () => [...app.host.querySelectorAll('[role="group"][aria-label="Activity actions"]')];
  const actionNames = () => groups().map((group) => [...group.querySelectorAll("button")].map((button) => button.getAttribute("aria-label") ?? button.textContent));
  try {
    await app.activate("wallet-a");
    await app.emit();
    for (const tab of ["Home", "Activity"]) {
      await app.click(tab);
      assert.equal(Boolean(app.button("View activity")), tab === "Home");
      assert.deepEqual(groups(), []);
      await app.expand("SETTLED PAYMENT");
      // Its proof file is being prepared, then offered: a courier
      // payment's is its real sealed handoff too.
      await act(async () => { await tick(); await tick(); });
      assert.deepEqual(actionNames(), [["This payment's sigil in the explorer", "Pay again", "Share handoff", "Add label"]]);
      const first = groups()[0].closest("li").querySelector("button[aria-expanded]");
      assert.equal(first.getAttribute("aria-expanded"), "true");

      await app.expand("RECEIVED PAYMENT");
      assert.equal(first.getAttribute("aria-expanded"), "false");
      assert.deepEqual(actionNames(), [["The sender's sigil in the explorer", "Add label"]]);
    }
    await app.click("Contacts");
    await app.click("Alice");
    assert.ok(app.button("Send to Alice"));
    assert.deepEqual(groups(), []);
  } finally { await app.close(); }
});

// A settled payment whose proof file is prepared only when a test says
// (`finish`), and the handoffs its Proof hands out (`shared`). With `hold`,
// each hand-out's wallet turn stays open until a test settles it
// (`settle("resolve" | "reject")`, the oldest first).
async function proofHarness({ hold = false } = {}) {
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false });
  app.book.contacts = [alice];
  const transfers = [{
    id: "sent", coin: "out", direction: "OUTGOING", status: "COMPLETED", amount: 3,
    counterparty: alice.card, payee: alice.id, payAgainTo: alice.id, courier: "https://courier.test",
    nullifier: "a".repeat(64), memo: "SETTLED PAYMENT", created: "2026-11-20T00:00:00.000Z",
  }];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
  const preparing = [];
  app.wallet.prepareHandoff = (id, { handOver = false } = {}) => new Promise((resolve, reject) => {
    preparing.push({ resolve: () => resolve({ id, handOver, text: "sealed" }), reject: () => reject(new Error("no proof")) });
  });
  const shared = [];
  const handing = [];
  app.wallet.shareHandoff = (id, handoff) => {
    shared.push({ id, text: handoff?.text });
    if (!hold) return Promise.resolve();
    return new Promise((resolve, reject) => { handing.push({ resolve, reject: () => reject(new Error("share failed")) }); });
  };
  const finish = async (how) => { await act(async () => { preparing.at(-1)[how](); await tick(); await tick(); }); };
  const settle = async (how) => { await act(async () => { handing.shift()[how](); await tick(); await tick(); }); };
  await app.activate("wallet-a");
  await app.emit();
  await app.click("Activity");
  await app.expand("SETTLED PAYMENT");
  // Long enough for a press still waiting to show (`PROOF_BUSY_MS`).
  const linger = async () => { await act(async () => { await new Promise((resolve) => setTimeout(resolve, 200)); }); };
  return { app, preparing, shared, finish, settle, linger };
}

test("real App: Proof pressed while its file is being prepared hands the file out once it is ready", async () => {
  const { app, preparing, shared, finish, linger } = await proofHarness();
  try {
    assert.equal(preparing.length, 1, "the row's file is prepared when it opens");
    // While it is prepared, Proof can be pressed: the press is remembered.
    await app.click("Share handoff");
    assert.deepEqual(shared, [], "nothing to hand out yet");
    assert.ok(app.button("Share handoff"), "a press answered within a moment changes no label");
    await linger();
    const waiting = app.button("Preparing proof");
    assert.ok(waiting?.disabled, "Proof says it is preparing, and takes no second press");
    assert.equal(waiting.textContent, "Preparing…");
    await finish("resolve");
    assert.deepEqual(shared, [{ id: "sent", text: "sealed" }], "the file is handed out once, as soon as it is ready");
    assert.ok(app.button("Share handoff") && !app.button("Preparing proof"));
    // A later press hands it out again, within the tap.
    await app.click("Share handoff");
    assert.equal(shared.length, 2);
  } finally { await app.close(); }
});

test("real App: Proof pressed while its file is being prepared hands nothing out if preparing fails", async () => {
  const { app, shared, finish } = await proofHarness();
  try {
    await app.click("Share handoff");
    await finish("reject");
    assert.deepEqual(shared, []);
    assert.ok(app.button("Proof file unavailable"), "the action says the wallet could not make the file");
    assert.equal(app.button("Share handoff"), undefined);
  } finally { await app.close(); }
});

test("real App: Proof pressed on a prepared file shows the press until its hand-out is done, and takes no second press meanwhile", async () => {
  const { app, shared, finish, settle, linger } = await proofHarness({ hold: true });
  try {
    await finish("resolve");
    assert.deepEqual(shared, [], "nothing is handed out unasked");
    // The share is called within the tap, before anything is awaited; a
    // second press before the row is drawn again does nothing.
    let within;
    await act(async () => {
      const button = app.button("Share handoff");
      button.click();
      within = shared.length;
      button.click();
      await tick();
    });
    assert.equal(within, 1, "the share starts within the tap");
    assert.equal(shared.length, 1, "a second press at once hands nothing out");
    await linger();
    const busy = app.button("Preparing proof");
    assert.ok(busy?.disabled, "the press shows while the wallet turn waits");
    assert.equal(busy.textContent, "Preparing…");
    await act(async () => { busy.dispatchEvent(new window.MouseEvent("click", { bubbles: true })); await tick(); });
    assert.equal(shared.length, 1, "a press meanwhile hands nothing out");
    await settle("resolve");
    const again = app.button("Share handoff");
    assert.ok(again && !again.disabled && !app.button("Preparing proof"));
    assert.equal(again.textContent, "Proof");
    await app.click("Share handoff");
    assert.equal(shared.length, 2, "a later press hands it out again");
    await settle("resolve");
  } finally { await app.close(); }
});

test("real App: Proof whose hand-out fails says so and can be pressed again", async () => {
  const { app, shared, finish, settle, linger } = await proofHarness({ hold: true });
  try {
    await finish("resolve");
    await app.click("Share handoff");
    await settle("reject");
    const failed = app.button("Share handoff");
    assert.equal(failed?.textContent, "Failed");
    assert.equal(failed.disabled, false, "a failed hand-out can be pressed again");
    await app.click("Share handoff");
    assert.equal(shared.length, 2);
    await linger();
    assert.equal(app.button("Preparing proof")?.textContent, "Preparing…");
    await settle("resolve");
    assert.equal(app.button("Share handoff")?.textContent, "Proof");
  } finally { await app.close(); }
});

test("real App: Activity opened to show a payment just sent sets a filter that lists it", async () => {
  const app = await filterHarness();
  app.wallet.pay = async () => {};
  const send = async () => {
    await app.click("Send");
    await app.payTo("payee");
    await app.amountKey("2");
    await app.click("Slide to send");
    // Send hands over to Activity after its short transition.
    await app.emit({ type: "balance_update" }, 600);
  };
  try {
    await app.click("Activity");
    await filterActivity(app, "Pending");
    await send();
    assert.equal(chosenFilter(app), "All", "Pending would hide it once sent");
    assert.match(app.host.textContent, /OUTGOING PAYMENT/);
    await filterActivity(app, "Sent");
    await send();
    assert.equal(chosenFilter(app), "Sent", "Sent lists it");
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
  assert.match(shown, /Sent to settled-forwarded/, "a payment to nobody the wallet can name says the address it paid");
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
    assert.ok(app.button("Tell Alice it was me"), "a request from a contact offers to say who paid");
    assert.equal(app.button("Tell Alice it was me").getAttribute("aria-pressed"), "false", "off until the payer turns it on");
    await app.click("Tell Alice it was me");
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

test("real App: paying a contact's card names them in Activity, and tells them nothing by default", async () => {
  const app = await harness({ initiallyActive: "wallet-a" });
  app.book.contacts = [alice];
  const paid = [];
  app.wallet.pay = async (to, amount, options) => { paid.push({ to, amount, tell: options.tellSender }); };
  try {
    await app.activate("wallet-a"); await app.click("Send");
    await app.click("Pay Alice"); await app.amountKey("2"); await app.click("Slide to send");
    assert.equal(JSON.stringify(paid), '[{"to":"alice-card","amount":2,"tell":false}]', "nobody told unless the switch is turned on");
    // The wallet names the holder of the card paid.
    app.wallet.getHistory = async () => ({ transfers: [{ id: "2", coin: "d", direction: "OUTGOING", counterparty: "alice-card", recipientMailbox: "mailbox-of-alice-card", payee: 1, status: "COMPLETED", amount: 2, courier: "https://courier.test", created: "2026-11-15T00:00:00.000Z" }],
      requested: [], contacts: app.book.contacts, introductions: [], publicationFailure: null });
    await app.emit();
    await app.click("Activity");
    assert.match(app.host.textContent, /Paid Alice/);
    // Send to offers Alice among its recent payees, after Onboard.
    await app.click("Send");
    const chips = [...app.host.querySelectorAll('[aria-label="Onboard and recent recipients"] button')].map((button) => button.getAttribute("aria-label"));
    assert.deepEqual(chips, ["Onboard someone new", "Pay Alice"]);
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
    assert.match(app.host.textContent, /Sent to alice-card/);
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

test("real App: Create tapped on the prerendered login is taken once, so the login shown after the wallet fails to open keeps its error", async () => {
  let made = 0;
  const app = await harness({
    newWallet: true, earlyTap: "Create new wallet",
    // Past a second attempt, one never finishes: a login that took the tap
    // again would otherwise go on making wallets.
    createWallet: () => (++made > 2 ? new Promise(() => {}) : Promise.reject(new Error("Could not read the saved wallet. Try again."))),
  });
  try {
    await app.settle(() => {});
    assert.equal(made, 1, "the early tap made the wallet once");
    assert.deepEqual(app.logins.map(login => login.createNow), [true, false], "the login shown again was not handed the tap");
    assert.equal(app.host.querySelector('[role="alert"]')?.textContent, "Could not read the saved wallet. Try again.");
    assert.ok(app.button("Create new wallet"));
    await app.click("Create new wallet");
    await app.settle(() => {});
    assert.equal(made, 2, "a new tap makes it again");
  } finally { await app.close(); }
});

test("real App: Create in a browser that refuses the wasm returns to the login with what to do", async () => {
  const message = "This browser would not start the wallet’s WebAssembly. Safari’s Lockdown Mode or a browser policy can block it: turn Lockdown Mode off for this site, or open the wallet in another browser.";
  const blocked = () => Object.assign(new Error(message, { cause: new EvalError("Refused to create a WebAssembly object") }), { name: "WalletWasmBlocked" });
  // The wallet made ahead fails the same way, and Create tries again.
  const app = await harness({ newWallet: true, createWallet: () => Promise.reject(blocked()) });
  try {
    await app.click("Create new wallet");
    await app.settle(() => {});
    assert.ok(app.button("Create new wallet"), "back at the login");
    assert.equal(app.host.querySelector('[role="alert"]')?.textContent, message);
  } finally { await app.close(); }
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
    assert.ok(app.button("Gift link"));
    assert.equal(app.button("Remove"), undefined, "no gift is removed from Activity");
  } finally { await app.close(); }
});

test("real App: a gift shows the status the wallet carries for it over the one stored here", async () => {
  const gift = { id: "g1", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "ready" };
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], carriedGifts: [{ secret: gift.secret, status: "claimed" }] });
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Gift received/);
    // A claimed gift opens for its label alone: no link, no Take back, no Remove.
    await app.expand("Gift received");
    assert.ok(app.button("Add label"));
    assert.equal(app.button("Gift link"), undefined, "a claimed gift's link is not offered");
    assert.equal(app.button("Take back"), undefined);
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
    await app.chooseSendOption("Gift");
    await app.amountKey("5");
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
    await app.payMany("alice-card", "payee"); await app.amountFor(0, "2");
    await app.settle(() => {});
    await app.amountFor(1, "3");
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
    if (amount) askingParsed(app, amount);
    const listed = [];
    app.wallet.pay = async (to, sats, options = {}) => { listed.push(options.reviewed?.listed ?? null); };
    try {
      await app.activate("wallet-a");
      await app.expand("Payment request");
      await app.click("Add them as a contact");
      await app.fill("Name", "Dana");
      await app.click([...app.host.querySelectorAll("form button")].find((b) => b.textContent === "Add and pay"));
      await app.settle(() => {});
      if (!amount) await app.amountKey("3");
      await app.click("Slide to send");
      await app.settle(() => {});
      assert.equal(JSON.stringify(listed), JSON.stringify([{ received: { contact: 1, hash: asking().hash } }]), `the contact's request record, ${amount ? "its amount filled" : "on the pad"}`);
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

test("real App: a gift whose payment the publisher does not hold yet reads as being sent, with no Take back, until it does", async () => {
  const secret = "6".repeat(32);
  const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", status: "not_ready", created: new Date().toISOString() };
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift] });
  app.wallet.fundedGifts = [gift.address];
  let confirmation = "pending";
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), transfers: [{ id: "40", direction: "OUTGOING", counterparty: gift.address, amount: 5, status: "PENDING", confirmation, created: gift.created }] });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.expand("₿ 5");
    assert.match(app.host.textContent, /Sending the gift's payment\./);
    assert.equal(app.button("Take back"), undefined, "nothing to take back while its coin cannot reach the courier");
    confirmation = "published";
    await app.emit();
    if (!app.button("Take back")) await app.expand("₿ 5");
    assert.ok(app.button("Take back"), "offered once the publisher holds it");
  } finally { await app.close(); }
});

test("real App: Take back refuses a gift whose payment has not gone out yet", async () => {
  const secret = "8".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.giveGift = async (_amount, keep) => { keep(secret); return secret; };
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), transfers: [{ id: "41", direction: "OUTGOING", counterparty: `addr-${secret}`, amount: 5, status: "PENDING", confirmation: "pending", created: new Date().toISOString() }] });
  // Its payment, unsent in the wallet's whole history too.
  app.wallet.fundedGifts = [`addr-${secret}`];
  app.wallet.unsentGifts = [`addr-${secret}`];
  let claimed;
  app.wallet.claimGift = async (value) => { claimed = value; return { alreadyReceived: false }; };
  try {
    await app.activate("wallet-a");
    await app.click("Activity"); await filterActivity(app, "Sent"); await app.click("Home");
    await app.click("Send"); await app.chooseSendOption("Gift"); await app.amountKey("5");
    await app.click("Slide to fund gift");
    await app.emit();
    await app.click("Take back"); await app.click("Confirm take back");
    assert.equal(claimed, undefined, "no claim waits on the giver's own send");
    assert.equal(chosenFilter(app), "Sent", "the gift result preserves the Sent filter in Activity");
    assert.match(app.host.textContent, /Could not take back the gift/);
    assert.match(app.host.textContent, /Its payment has not gone out yet/);
  } finally { await app.close(); }
});

test("real App: a gift whose payment is past Activity's page but unsent in the wallet's whole history offers no Take back, and confirming one is refused", async () => {
  const secret = "5".repeat(32);
  const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", status: "not_ready", created: new Date().toISOString() };
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift] });
  // Twenty newer transfers: Activity's page does not list its payment.
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => ({ ...(await history(...args)), transfers: Array.from({ length: 20 }, (_, i) => ({ id: String(100 + i), direction: "INCOMING", counterparty: `other-${i}`, amount: 1, status: "COMPLETED", created: "2026-11-28T00:00:00.000Z" })) });
  // The wallet's whole history holds it, unsent.
  app.wallet.fundedGifts = [gift.address];
  app.wallet.unsentGifts = [gift.address];
  let claimed;
  app.wallet.claimGift = async (value) => { claimed = value; return { alreadyReceived: false }; };
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    await app.expand("₿ 5");
    assert.match(app.host.textContent, /Sending the gift's payment\./);
    assert.equal(app.button("Take back"), undefined, "unsent, though Activity's page does not list it");
    // Read as sent by the last refresh, unsent again by the confirmation
    // (or unreadable then): the read taken as it is confirmed decides.
    for (const [now, said] of [["unsent", /Its payment has not gone out yet/], ["unread", /Its payment could not be checked, so nothing was taken back/]]) {
      app.wallet.unsentGifts = [];
      await app.emit();
      await app.settle(() => {});
      if (!app.button("Take back")) await app.expand("₿ 5");
      await app.click("Take back");
      const funded = app.wallet.giftsFunded;
      if (now === "unsent") app.wallet.unsentGifts = [gift.address];
      else app.wallet.giftsFunded = async () => { throw new Error("The wallet could not be read"); };
      await app.click("Confirm take back");
      await app.settle(() => {});
      app.wallet.giftsFunded = funded;
      assert.equal(claimed, undefined, `${now}: no claim started`);
      assert.match(app.host.textContent, /Could not take back the gift/, now);
      assert.match(app.host.textContent, said, now);
    }
  } finally { await app.close(); }
});

test("real App: Take back from Send's gift card refuses an unsent payment before the refresh after funding lands", async () => {
  const secret = "4".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  // The refresh after funding does not come back while the card is shown.
  let funded = false;
  const history = app.wallet.getHistory;
  app.wallet.getHistory = async (...args) => (funded ? new Promise(() => {}) : history(...args));
  app.wallet.giveGift = async (_amount, keep) => { keep(secret); funded = true; return secret; };
  // The wallet's whole history holds its payment, unsent.
  app.wallet.fundedGifts = [`addr-${secret}`];
  app.wallet.unsentGifts = [`addr-${secret}`];
  let claimed;
  app.wallet.claimGift = async (value) => { claimed = value; return { alreadyReceived: false }; };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.chooseSendOption("Gift"); await app.amountKey("5");
    await app.click("Slide to fund gift");
    await app.click("Take back"); await app.click("Confirm take back");
    await app.settle(() => {});
    assert.equal(claimed, undefined, "no claim waits on the giver's own send");
    assert.match(app.host.textContent, /Its payment has not gone out yet/);
  } finally { await app.close(); }
});

for (const [active, instance] of [["wallet-b", undefined], ["wallet-a", "copy-other"]]) {
  test(`real App: a claim resumed by a wallet that did not make the gift reads as receiving it (${active}${instance ? `, ${instance}` : ""})`, async () => {
    const secret = "3".repeat(32);
    // Made by wallet A (another keyfile of it, where `instance` says so) in this browser.
    const gift = { id: "gift-a", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", ...(instance ? { instance } : {}), status: "ready", created: new Date().toISOString() };
    const app = await harness({ initiallyActive: active, givenGifts: [gift] });
    app.wallet.pendingGifts = () => [secret];
    const resumed = [];
    app.wallet.claimGift = (value, onProgress) => { resumed.push(value); onProgress("waiting"); return new Promise(() => {}); };
    try {
      await app.activate(active);
      await app.settle(() => {});
      assert.deepEqual(resumed, [secret]);
      assert.match(app.host.textContent, /Waiting for your gift/);
      assert.doesNotMatch(app.host.textContent, /take back the gift/i);
    } finally { await app.close(); }
  });
}

// A claim keeps sweeping and waiting in the background: once its notice is
// dismissed, its later steps do not raise it again; its outcome is told.
test("real App: a dismissed gift notice stays dismissed while the claim goes on, until its outcome", async () => {
  const secret = "4".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pendingGifts = () => [secret];
  let step, finish;
  app.wallet.claimGift = (value, onProgress) => {
    step = onProgress;
    onProgress("waiting");
    return new Promise((resolve) => { finish = () => resolve({ alreadyReceived: false }); });
  };
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Waiting for your gift/);
    await app.click("Dismiss");
    assert.doesNotMatch(app.host.textContent, /Waiting for your gift/);
    await app.settle(() => step("sweeping"));
    await app.settle(() => step("waiting"));
    assert.doesNotMatch(app.host.textContent, /your gift/, "the claim's steps raise nothing");
    await app.settle(finish);
    assert.match(app.host.textContent, /Gift received/);
    await app.click("Dismiss");
    assert.doesNotMatch(app.host.textContent, /Gift received/);
  } finally { await app.close(); }
});

test("real App: a gift claimed into this wallet reads Gift claimed", async () => {
  const secret = "5".repeat(32);
  const coin = "ef".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pendingGifts = () => [secret];
  app.wallet.claimGift = async () => ({ alreadyReceived: false, coin });
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.equal(JSON.parse(app.metadata.getItem("glass_payees"))[`coin:${coin}`], "gift");
    app.wallet.getHistory = async () => ({
      transfers: [{ id: "swept", coin, direction: "INCOMING", counterparty: "gift-destination", status: "COMPLETED", amount: 21, created: "2026-11-15T00:00:00.000Z" },
        { id: "other", coin: "01".repeat(32), direction: "INCOMING", counterparty: "elsewhere", status: "COMPLETED", amount: 3, created: "2026-11-14T00:00:00.000Z" }],
      requested: [], contacts: [], introductions: [], publicationFailure: null,
    });
    await app.emit();
    assert.match(app.host.textContent, /Gift claimed/);
    assert.match(app.host.textContent, /Received/, "another payment still reads Received");
  } finally { await app.close(); }
});

// Two claims resumed together: dismissing the notice on show quiets only
// the gift it belongs to.
test("real App: dismissing one gift's notice leaves another gift's claim to tell its steps", async () => {
  const first = "5".repeat(32), second = "6".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pendingGifts = () => [first, second];
  const steps = {}, finish = {};
  app.wallet.claimGift = (value, onProgress) => {
    steps[value] = onProgress;
    onProgress("waiting");
    return new Promise((resolve) => { finish[value] = () => resolve({ alreadyReceived: false }); });
  };
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.deepEqual(Object.keys(steps).sort(), [first, second]);
    assert.match(app.host.textContent, /Waiting for your gift/);
    // The notice on show is the second gift's, the last to raise it.
    await app.click("Dismiss");
    assert.doesNotMatch(app.host.textContent, /your gift/);
    await app.settle(() => steps[first]("sweeping"));
    assert.match(app.host.textContent, /Moving your gift into your wallet/, "the other gift's step still shows");
    await app.click("Dismiss");
    await app.settle(() => steps[first]("waiting"));
    await app.settle(() => steps[second]("waiting"));
    assert.doesNotMatch(app.host.textContent, /your gift/, "each dismissed claim stays quiet");
    await app.settle(() => finish[first]());
    assert.match(app.host.textContent, /Gift received/);
  } finally { await app.close(); }
});

// Dismiss quiets the gift of the notice the banner shows, even where
// another gift's claim has set its own since and the banner has yet to
// show it.
test("real App: Dismiss quiets the gift whose notice is on show, not one set since", async () => {
  const first = "8".repeat(32), second = "9".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pendingGifts = () => [first, second];
  const steps = {};
  app.wallet.claimGift = (value, onProgress) => {
    steps[value] = onProgress;
    onProgress("waiting");
    return new Promise(() => {});
  };
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.deepEqual(Object.keys(steps).sort(), [first, second]);
    await app.settle(() => steps[first]("sweeping"));
    assert.match(app.host.textContent, /Moving your gift into your wallet/, "the first gift's notice is on show");
    const dismiss = app.button("Dismiss");
    assert.ok(dismiss);
    // The second gift's step is set, and Dismiss tapped on the first's
    // banner before it re-renders.
    await app.settle(() => { steps[second]("receiving"); dismiss.click(); });
    assert.match(app.host.textContent, /Verifying your gift/, "the second gift's step stays");
    await app.settle(() => steps[first]("waiting"));
    assert.doesNotMatch(app.host.textContent, /Waiting for your gift/, "the first gift, dismissed, stays quiet");
    assert.match(app.host.textContent, /Verifying your gift/);
    await app.settle(() => steps[second]("sweeping"));
    assert.match(app.host.textContent, /Moving your gift into your wallet/, "the second gift still tells its steps");
  } finally { await app.close(); }
});

// The claim's outcome set while the banner still shows one of its steps:
// Dismiss on that step leaves the outcome, unseen, to show; a later step of
// the same gift it takes down.
test("real App: dismissing a gift's step leaves its outcome set since, and takes down a later step", async () => {
  const secret = "3".repeat(32);
  const app = await harness({ initiallyActive: "wallet-a" });
  app.wallet.pendingGifts = () => [secret];
  let step, finish;
  app.wallet.claimGift = (value, onProgress) => {
    step = onProgress;
    onProgress("waiting");
    return new Promise((resolve) => { finish = () => resolve({ alreadyReceived: false }); });
  };
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Waiting for your gift/);
    // A later step of the same gift is set, and Dismiss tapped on the
    // earlier one before the banner re-renders: both go.
    const dismiss = app.button("Dismiss");
    await app.settle(() => { step("sweeping"); dismiss.click(); });
    assert.doesNotMatch(app.host.textContent, /your gift/, "the later step goes with the one dismissed");
  } finally { await app.close(); }

  const again = await harness({ initiallyActive: "wallet-a" });
  again.wallet.pendingGifts = () => [secret];
  again.wallet.claimGift = (value, onProgress) => {
    step = onProgress;
    onProgress("waiting");
    return new Promise((resolve) => { finish = () => resolve({ alreadyReceived: false }); });
  };
  try {
    await again.activate("wallet-a");
    await again.settle(() => {});
    assert.match(again.host.textContent, /Waiting for your gift/);
    const dismiss = again.button("Dismiss");
    // The claim ends, its outcome set, and Dismiss is tapped on the step
    // still on show.
    await act(async () => { finish(); await tick(); dismiss.click(); });
    assert.match(again.host.textContent, /Gift received/, "the outcome stays");
    await again.click("Dismiss");
    assert.doesNotMatch(again.host.textContent, /Gift received/);
  } finally { await again.close(); }
});

test("real App: a take-back resumed as the app opens says it is taking the gift back", async () => {
  const secret = "7".repeat(32);
  const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", status: "ready", created: new Date().toISOString() };
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift] });
  app.wallet.pendingGifts = () => [secret];
  const resumed = [];
  app.wallet.claimGift = (value, onProgress) => { resumed.push(value); onProgress("waiting"); return new Promise(() => {}); };
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.deepEqual(resumed, [secret]);
    assert.match(app.host.textContent, /Waiting to take back the gift/);
    assert.doesNotMatch(app.host.textContent, /Waiting for your gift/);
  } finally { await app.close(); }
});

// A take-back started in Activity, then the page reloaded while its claim
// waits: the claim resumed reads as a take-back for the wallet that started
// it, whatever its record says, and for no other.
for (const [label, record, reloadedAs, wording] of [
  ["a restored copy of the wallet", { owner: "wallet-a", instance: "copy-old" }, "wallet-a", /Waiting to take back the gift/],
  ["a record that names no wallet", {}, "wallet-a", /Waiting to take back the gift/],
  ["another wallet opened after it", {}, "wallet-b", /Waiting for your gift/],
]) {
  test(`real App: a take-back from Activity resumed after a reload keeps its wording for the wallet that started it (${label})`, async () => {
    const secret = "2".repeat(32);
    const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, ...record, status: "ready", created: new Date().toISOString() };
    const givenGifts = [gift];
    const takeBacks = new Map();
    const first = await harness({ initiallyActive: "wallet-a", givenGifts, takeBacks });
    first.wallet.fundedGifts = [gift.address];
    first.wallet.claimGift = (value, onProgress) => { onProgress("waiting"); return new Promise(() => {}); };
    try {
      await first.activate("wallet-a");
      await first.emit();
      await first.settle(() => {});
      await first.expand("₿ 5");
      await first.click("Take back"); await first.click("Confirm take back");
      await first.settle(() => {});
      assert.match(first.host.textContent, /Waiting to take back the gift/);
      assert.deepEqual(takeBacks.get(gift.id)?.identity, "wallet-a", "kept, naming the wallet taking it back");
    } finally { await first.close(); }
    // The reload: the same browser's records, the claim pending.
    const app = await harness({ initiallyActive: reloadedAs, givenGifts, takeBacks });
    app.wallet.pendingGifts = () => [secret];
    const resumed = [];
    app.wallet.claimGift = (value, onProgress) => { resumed.push(value); onProgress("waiting"); return new Promise(() => {}); };
    try {
      await app.activate(reloadedAs);
      await app.settle(() => {});
      assert.deepEqual(resumed, [secret]);
      assert.match(app.host.textContent, wording);
      if (reloadedAs !== "wallet-a") assert.doesNotMatch(app.host.textContent, /take back the gift/i);
    } finally { await app.close(); }
  });
}

test("real App: a take-back resumed after a reload keeps its wording and settles its marker for a received gift past Activity's 7 days", async () => {
  const secret = "9".repeat(32);
  // Swept, so Activity marks it received, and older than 7 days, so
  // Activity no longer lists it; the returned coin is still being credited.
  const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, status: "claimed", created: new Date(Date.now() - 8 * 24 * 3600 * 1000).toISOString() };
  const takeBacks = new Map([[gift.id, { identity: "wallet-a", instance: null }]]);
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], takeBacks });
  app.wallet.pendingGifts = () => [secret];
  let finish;
  app.wallet.claimGift = (value, onProgress) => {
    onProgress("waiting");
    return new Promise((resolve) => { finish = (stage) => { onProgress(stage); if (stage === "done") resolve({ alreadyReceived: false }); }; });
  };
  try {
    await app.activate("wallet-a");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Waiting to take back the gift/);
    await app.settle(() => finish("receiving"));
    assert.match(app.host.textContent, /Verifying the returned gift/);
    assert.doesNotMatch(app.host.textContent, /Verifying your gift/);
    assert.equal(takeBacks.has(gift.id), true);
    await app.settle(() => finish("done"));
    assert.match(app.host.textContent, /Gift returned to your wallet/);
    assert.equal(takeBacks.has(gift.id), false, "its marker goes once the claim settles");
  } finally { await app.close(); }
});

test("real App: a take-back's marker goes once its claim settles, and stays while it fails", async () => {
  const secret = "1".repeat(32);
  const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, status: "ready", created: new Date().toISOString() };
  const takeBacks = new Map();
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], takeBacks });
  app.wallet.fundedGifts = [gift.address];
  let outcome = "fail";
  app.wallet.claimGift = async () => { if (outcome === "fail") throw new Error("Courier unavailable"); return { alreadyReceived: false }; };
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    await app.expand("₿ 5");
    await app.click("Take back"); await app.click("Confirm take back");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Could not take back the gift/);
    assert.equal(takeBacks.has(gift.id), true, "kept with the pending claim");
    outcome = "returned";
    if (!app.button("Take back")) await app.expand("₿ 5");
    await app.click("Take back"); await app.click("Confirm take back");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Gift returned to your wallet/);
    assert.equal(takeBacks.has(gift.id), false, "gone once the claim settled");
  } finally { await app.close(); }
});

test("real App: a gift taken back reads Gift taken back, and its returned coin Gift returned", async () => {
  const secret = "3".repeat(32);
  const coin = "cd".repeat(32);
  const gift = { id: "gift-own", secret, address: `addr-${secret}`, amount: 5, status: "ready", created: new Date().toISOString() };
  const takenBacks = new Map();
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], takenBacks });
  app.wallet.fundedGifts = [gift.address];
  app.wallet.claimGift = async () => ({ alreadyReceived: false, coin });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    await app.expand("₿ 5");
    await app.click("Take back"); await app.click("Confirm take back");
    await app.settle(() => {});
    assert.match(app.host.textContent, /Gift returned to your wallet/);
    assert.equal(takenBacks.get(gift.id), coin, "kept beside the record, with the coin it returned");
    app.wallet.getHistory = async () => ({ transfers: [{ id: "7", coin, direction: "INCOMING", counterparty: "fresh-address", status: "COMPLETED", amount: 5, created: new Date().toISOString() }],
      requested: [], contacts: [], introductions: [], publicationFailure: null });
    await app.emit();
    await app.settle(() => {});
    assert.match(app.host.textContent, /Gift taken back/);
    assert.match(app.host.textContent, /Gift returned/);
    assert.doesNotMatch(app.host.textContent, /Gift received/);
  } finally { await app.close(); }
});

test("real App: the giver's own gift link entered in Send takes the gift back, and reads Gift taken back", async () => {
  const secret = "6".repeat(32);
  const coin = "ef".repeat(32);
  const gift = { id: "gift-entered", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", status: "ready", created: new Date().toISOString() };
  const takenBacks = new Map();
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], takenBacks, giftSecret: secret });
  app.wallet.fundedGifts = [gift.address];
  let claimed;
  app.wallet.claimGift = async (value) => { claimed = value; return { alreadyReceived: false, coin }; };
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.payTo(`https://wallet.test/#gift=${secret}`);
    await app.settle(() => {});
    assert.equal(claimed, secret);
    assert.match(app.host.textContent, /Gift returned to your wallet/);
    assert.equal(takenBacks.get(gift.id), coin, "marked taken back, as when the link is opened");
  } finally { await app.close(); }
});

test("real App: a returned coin still reads Gift returned once its gift's row is past Activity's 7 days", async () => {
  const secret = "7".repeat(32);
  const coin = "ab".repeat(32);
  const gift = { id: "gift-old", secret, address: `addr-${secret}`, amount: 5, status: "claimed", created: new Date(Date.now() - 8 * 24 * 3600 * 1000).toISOString() };
  const takenBacks = new Map([[gift.id, coin]]);
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift], takenBacks });
  app.wallet.getHistory = async () => ({ transfers: [{ id: "8", coin, direction: "INCOMING", counterparty: "fresh-address", status: "COMPLETED", amount: 5, created: new Date().toISOString() }],
    requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    assert.doesNotMatch(app.host.textContent, /Gift taken back/, "the gift's own row is past its 7 days");
    assert.match(app.host.textContent, /Gift returned/);
  } finally { await app.close(); }
});

test("real App: a gift the recipient claimed still reads Gift received, its marker absent", async () => {
  const gift = { id: "g-claimed", secret: "4".repeat(32), address: "claimed-address", created: new Date().toISOString(), amount: 5, status: "claimed" };
  const app = await harness({ initiallyActive: "wallet-a", givenGifts: [gift] });
  try {
    await app.activate("wallet-a");
    assert.match(app.host.textContent, /Gift received/);
    assert.doesNotMatch(app.host.textContent, /Gift taken back/);
  } finally { await app.close(); }
});

test("real App: Gift QR opens with Copy and Share after funding returns the link", async () => {
  const shared = [];
  const app = await harness({ initiallyActive: "wallet-a", share: async ({ url }) => shared.push(url) });
  const secret = "d".repeat(32);
  let complete;
  const fundedAmounts = [];
  app.wallet.giveGift = (amount, keep) => {
    fundedAmounts.push(amount);
    keep(secret);
    return new Promise((resolve) => { complete = () => resolve(secret); });
  };
  try {
    await app.activate("wallet-a");
    await app.click("Send"); await app.chooseSendOption("Gift"); await app.amountKey("5");
    assert.equal(complete, undefined);
    await app.click("Slide to fund gift");
    assert.deepEqual(fundedAmounts, [5], "the slide starts funding once");
    assert.equal(app.button("Copy link"), undefined);
    assert.equal(app.button("Share"), undefined);
    await app.settle(complete);
    assert.deepEqual(fundedAmounts, [5], "showing the funded link does not fund it again");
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
      await app.chooseSendOption("Gift"); await app.amountKey("5");
      await app.click("Slide to fund gift");
      await app.click("Activity");
      assert.match(app.host.textContent, /Sending the gift's payment/, "being paid here: neither funded nor refused yet");
      assert.equal(app.expandable("Gift"), false, "nothing to offer while it is being paid");
      assert.equal(giftLink(app), false);
      if (made) app.wallet.fundedGifts = [`addr-${secret}`];
      await app.settle(() => finish());
      await app.emit();
      if (made) {
        if (!giftLink(app)) await app.expand("Gift");
        assert.equal(giftLink(app), true, "funded, as the wallet's history says");
        assert.doesNotMatch(app.host.textContent, /Not funded/);
      } else {
        assert.match(app.host.textContent, /Not funded/, "not funded, as the wallet's history says");
        assert.equal(app.expandable("Gift"), false, "no link, no Take back, no Remove: nothing to open");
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
      assert.match(app.host.textContent, shown, answer);
      // Only a paid one has anything to open: its link and Take back.
      assert.equal(app.expandable("Gift"), answer === "paid", answer);
      if (answer === "paid") await app.expand("Gift");
      assert.equal(giftLink(app), answer === "paid", `${answer}: its link only once the wallet says it was paid`);
      assert.equal(givenGifts.length, 1, "its record stays");
      // Its amount: with a minus sign in the sent colour once its payment
      // left the wallet; with no sign, the row dimmed, until then.
      const amount = [...app.host.querySelectorAll("div.text-\\[14px\\].font-medium")].find((el) => /^-?₿/.test(el.textContent) && el.textContent.replace(/\s/g, "").endsWith("₿5"));
      assert.ok(amount, `${answer}: the gift's amount`);
      if (answer === "paid") {
        assert.match(amount.textContent, /^-₿/, "a funded gift counts as sent");
        assert.match(amount.className, /text-red-600/);
        assert.doesNotMatch(amount.parentElement.className, /opacity-60/);
      } else {
        assert.doesNotMatch(amount.textContent, /^-/, `${answer}: no sign`);
        assert.doesNotMatch(amount.className, /text-red-600|text-green-700/);
        assert.match(amount.parentElement.className, /opacity-60/, `${answer}: dimmed`);
      }
    } finally { await app.close(); }
  }
});

test("real App: a gift another wallet paid is unknown here, not unfunded, and has nothing to open", async () => {
  const secret = "7".repeat(32);
  // Paid by wallet A in this browser; wallet B is open now, on the same
  // network, and its history holds no payment to it.
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", instance: "copy-1", created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-b", givenGifts });
  try {
    await app.activate("wallet-b");
    await app.emit();
    await app.settle(() => {});
    assert.doesNotMatch(app.host.textContent, /Not funded/, "B's history says nothing of A's gift");
    assert.match(app.host.textContent, /Not paid from this wallet/);
    assert.equal(app.tappable("Gift"), false);
    assert.equal(giftLink(app), false);
    assert.equal(givenGifts.length, 1);
  } finally { await app.close(); }
});

test("real App: a gift the wallet did not pay reads Not funded, keeps its record and has nothing to open", async () => {
  const secret = "8".repeat(32);
  const givenGifts = [{ id: "gift-1", secret, address: `addr-${secret}`, amount: 5, owner: "wallet-a", instance: "copy-1", created: new Date().toISOString() }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    assert.match(app.host.textContent, /Not funded: the wallet sent nothing\./);
    assert.equal(app.tappable("Gift"), false);
    assert.equal(app.button("Remove"), undefined);
    assert.equal(givenGifts.length, 1);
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
    assert.equal(giftLink(app), false, "its link waits for the copy that paid it");
    assert.doesNotMatch(app.host.textContent, /Not funded/, "this copy's history says nothing of it");
    assert.match(app.host.textContent, /Not paid from this wallet/);
  } finally { await app.close(); }
});

test("real App: no Activity row offers Remove, and a row left with nothing to do or say does not open", async () => {
  const queued = { id: "q-one", address: "payee", amount: 2, created: "2026-11-14T00:00:00.000Z" };
  const own = request("own-request", "OWN REQUEST");
  // An ask the faucet refused, on a network whose faucet offers no welcome
  // now: nothing to retry.
  const ask = { ...request("faucet-wallet-a", "", 5), faucet: true, provider: null, state: "failed", unavailable: "closed", note: "The faucet is closed", attempt: "refused", before: [] };
  const givenGifts = [{ id: "g1", secret: "0123456789abcdef0123456789abcdef", address: "gift-address", created: new Date().toISOString(), amount: 5, status: "claimed" }];
  const app = await harness({ initiallyActive: "wallet-a", givenGifts, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_queued", JSON.stringify([queued]));
    metadata.setItem("glass_requests", JSON.stringify([own, ask]));
  } });
  app.book.contacts = [alice];
  app.book.sent = [{ contact: 1, contact_name: "Alice", request: "r", hash: "938c3cb5353d1ddb71a5061edd4df790a5f6b554652cb47689c2bfeb7bd46fe2", address: "r", amount: 5, memo: "dinner", created: 1_800_000_000, state: "declined", changed_at: 1_800_000_100 }];
  const removal = () => [...app.host.querySelectorAll("button")].filter(button => /^Remove/.test(button.textContent) || /^Remove/.test(button.getAttribute("aria-label") ?? ""));
  try {
    await app.activate("wallet-a");
    await app.emit();
    await app.settle(() => {});
    // A queued payment: Send again alone.
    await app.click("Queued payment");
    assert.ok(app.button("Send again"));
    assert.deepEqual(removal(), []);
    // The wallet's own request: Show QR alone.
    await app.expand("OWN REQUEST");
    assert.ok(app.button("Show this request"));
    assert.equal(app.button("Remove this request"), undefined);
    assert.deepEqual(removal(), []);
    // The ask the faucet refused has nothing to retry, and still opens to
    // say why.
    await app.expand("Asked Faucet");
    assert.match(app.host.textContent, /The faucet is closed/);
    assert.equal(app.button("Retry"), undefined);
    assert.deepEqual(removal(), []);
    // A claimed gift opens for its label alone.
    await app.expand("Gift received");
    assert.ok(app.button("Add label"));
    assert.deepEqual(removal(), []);
    // With nothing left to do or say, a row is no button: a request that
    // ended unpaid.
    const ended = "Alice deleted your request";
    assert.match(app.host.textContent, new RegExp(ended));
    assert.equal(app.tappable(ended), false, `${ended}: not tappable`);
    assert.equal(app.expandable(ended), false, `${ended}: no aria-expanded`);
    assert.deepEqual(removal(), []);
  } finally { await app.close(); }
});

// The X accounts the tests' handles belong to (`{ handle, id }` entries,
// tips.js): @old is @max's account before it renamed.
const ACCOUNT = { max: "1", old: "1", bob: "3", bea: "4", newer: "5", olddave: "6", new: "7", maxx: "8" };
const entries = (...handles) => JSON.stringify(handles.map(handle => ({ handle, id: ACCOUNT[handle] })));

// Payouts are collected for as long as the service owes this wallet any
// (web/README.md, Tips): a handle bound to another wallet mid-claim is
// linked here no more, yet its payout, still arriving, is collected on each
// later sync until the service says nothing is owed to this wallet there.
test("real App: a payout still arriving is collected after the handle moves to another wallet", async () => {
  const calls = [];
  let owed = true;
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => {
      calls.push(["collect", handle]);
      if (!owed) throw Object.assign(new Error("key"), { namesCode: "key" });
      return [{ escrow: "e".repeat(64), address: "a".repeat(64), amount: 35, state: "arriving" }];
    },
    // Another wallet holds @max now.
    topUp: async handle => { calls.push(["topUp", handle]); throw Object.assign(new Error("key"), { namesCode: "key" }); },
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  // A sync an hour on: past the tips' and the top-up's intervals.
  const sync = async () => { later += 60 * 60 * 1000; await app.emit(); };
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls, [["collect", "max"], ["topUp", "max"]]);
    assert.equal(app.metadata.getItem("glass_x_handle"), "[]", "linked no more");
    assert.equal(app.metadata.getItem("glass_x_owed"), entries("max"));
    await sync();
    assert.deepEqual(calls.at(-1), ["collect", "max"], "collected on though no longer linked");
    // Credited and acknowledged: the service owes this wallet nothing there.
    owed = false;
    await sync();
    assert.equal(app.metadata.getItem("glass_x_owed"), "[]");
    const before = calls.length;
    await sync();
    assert.equal(calls.length, before, "nothing is asked for a handle owed nothing");
  } finally { await app.close(); }
});

// A wallet restored here is asked once which X handle it linked
// (web/README.md, Tips): the restore saves the question in its metadata
// (client-wallet.js), `seedAsked` here. A handle entered has the sync take
// up the addresses the wallet's uploads named (`recover`) until that
// succeeds, across reloads, and then ask the service whether the key holds
// the handle (`account`); none entered, nothing is asked of the service on
// its own. `calls` records the service's side.
// The keyfile instance of the wallet `view` names, as the adapter tells it
// (`names.install`): in this harness, `install-<identity>`, the instance
// `seedAsked` saves its questions under.
function restoringNames(calls, { reachable = () => true, bound = () => true, owed = () => [], saved = () => [] } = {}) {
  return {
    install: (view) => (view?.identity ? `install-${view.identity}` : null),
    // The X accounts the restored keyfile records (`named_accounts`).
    savedAccounts: async () => saved(),
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => { calls.push(["collect", handle]); return []; },
    collectOwed: async id => { calls.push(["collectOwed", id]); return owed(); },
    topUp: async handle => { calls.push(["topUp", handle]); },
    recover: async id => {
      calls.push(["recover", id]);
      if (!reachable()) throw Object.assign(new Error("out of reach"), { namesCode: "unreachable" });
      return true;
    },
    ownAccount: async handle => {
      calls.push(["ownAccount", handle]);
      return bound() ? ACCOUNT[handle] ?? "1" : null;
    },
  };
}
const RESTORE_KEY = "glass_x_restore";
const seedAsked = (...owners) => ({ stored }) => {
  for (const owner of owners) stored.set(metadataKey(owner, RESTORE_KEY), restoreSaved(restoreAsked(`install-${owner}`)));
};
// The state of the question saved (`"ask"`, `"none"`, `"owed"`), or null.
const savedState = (text) => restoreQuestion(text)?.state ?? null;
const askedAboutHandle = app => app.host.textContent.includes("If you linked X handles to this wallet, enter them so tips sent to them are found again.");
const recovers = calls => calls.filter(([call]) => call === "recover").length;
// A sync an hour on: past the tips' and the top-up's intervals.
function syncing(app, clock) { return async () => { clock.later += 60 * 60 * 1000; await app.emit(); }; }

test("real App: a wallet made here is never asked about a handle, nor recovers on its own", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later });
  try {
    await app.activate("wallet-a"); await app.emit();
    await syncing(app, clock)(); await syncing(app, clock)();
    assert.equal(askedAboutHandle(app), false);
    assert.equal(recovers(calls), 0);
  } finally { await app.close(); }
});

test("real App: a restored wallet is asked once, and the question survives a reload unanswered", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(askedAboutHandle(app));
    assert.ok(app.button("Find my tips") && app.button("I didn't link one"));
    await syncing(app, clock)();
    assert.equal(recovers(calls), 0, "nothing is recovered before an answer");
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.ok(askedAboutHandle(reloaded), "asked again after the reload");
    assert.equal(recovers(calls), 0);
  } finally { await reloaded?.close(); }
});

test("real App: a handle that is not one is refused in the question, and nothing is saved", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "max-1");
    await app.click("Find my tips");
    assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/);
    assert.ok(askedAboutHandle(app), "still asked");
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    assert.equal(recovers(calls), 0);
  } finally { await app.close(); }
});

// The question's field shows what was typed and reads it once: a second
// `@` or a space inside is refused, never read as `max`.
test("real App: the question refuses a malformed handle as typed", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    for (const value of ["@@max", "@ max"]) {
      await app.fill("X handles", value);
      assert.equal(app.host.querySelector('input[aria-label="X handles"]').value, value, "shown as typed");
      await app.click("Find my tips");
      assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/, value);
      assert.ok(askedAboutHandle(app), "still asked");
      assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    }
    assert.equal(recovers(calls), 0);
  } finally { await app.close(); }
});

// The question reads the whole handle pasted: `@` and 15 characters fit,
// and one too long is refused, never saved as a shorter one.
test("real App: the question refuses a handle too long rather than recover a shorter one", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    const field = app.host.querySelector('input[aria-label="X handles"]');
    assert.ok(field.maxLength === -1 || field.maxLength >= 16, "the field does not cut a pasted @handle short");
    await app.fill("X handles", "abcdefghijklmnop");
    await app.click("Find my tips");
    assert.match(app.host.textContent, /Not an X handle: 1 to 15 letters, digits or _/);
    assert.ok(askedAboutHandle(app), "still asked");
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
    await app.fill("X handles", "@abcdefghijklmno");
    await app.click("Find my tips");
    assert.equal(askedAboutHandle(app), false);
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => call === "ownAccount"), [["ownAccount", "abcdefghijklmno"]], "the handle pasted, whole");
  } finally { await app.close(); }
});

// The handle the key still holds: recovered first, retried after a failure
// and after a reload, then linked, collected for and topped up, and no
// more recovery once it succeeded.
test("real App: a handle entered after a restore recovers until it succeeds, across a reload, then is linked", async () => {
  const calls = [];
  let reachable = false;
  const clock = { later: 0 };
  const names = () => restoringNames(calls, { reachable: () => reachable });
  const app = await harness({ initiallyActive: "wallet-a", names: names(), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "@Max");
    await app.click("Find my tips");
    await app.emit();
    assert.equal(askedAboutHandle(app), false, "answered");
    assert.deepEqual(restoreQuestion(app.metadata.getItem(RESTORE_KEY)), { state: "owed", handles: ["max"], install: "install-wallet-a" }, "recovery owed, under the restore that asked");
    assert.equal(recovers(calls), 1);
    assert.deepEqual(calls[0], ["ownAccount", "max"], "the handle's account is asked of the service first");
    await syncing(app, clock)();
    assert.equal(recovers(calls), 2, "asked again after a failure");
    assert.equal(app.metadata.getItem("glass_x_handle"), null, "nothing linked yet");
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: names(), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(recovers(calls), 3, "and again after a reload");
    assert.equal(askedAboutHandle(reloaded), false, "not asked again");
    reachable = true;
    calls.length = 0;
    await reloaded.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: names(), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.deepEqual(calls.slice(0, 3), [["ownAccount", "max"], ["recover", "1"], ["collectOwed", "1"]]);
    assert.equal(reloaded.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(reloaded.metadata.getItem("glass_x_handle"), entries("max"), "linked: the key holds it");
    assert.ok(calls.some(([call, handle]) => call === "collect" && handle === "max"), "collected for");
    assert.ok(calls.some(([call, handle]) => call === "topUp" && handle === "max"), "and topped up");
    await reloaded.click("Contacts");
    assert.ok(reloaded.button("@max"), "shown as linked");
    const before = recovers(calls);
    await reloaded.emit({ type: "balance_update" }, 310);
    await reloaded.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: names(), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(recovers(calls), before, "not once it succeeded");
  } finally { await reloaded?.close(); }
});

test("real App: a handle entered that no key of this wallet's holds is not linked, and nothing is recovered for it", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls, { bound: () => false }), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "maxx");
    await app.click("Find my tips");
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => ["ownAccount", "recover", "collectOwed"].includes(call)), [["ownAccount", "maxx"]], "no key of this wallet's to recover with");
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "not asked again");
    assert.equal(app.metadata.getItem("glass_x_handle"), null, "no link");
    assert.equal(calls.some(([call]) => call === "topUp"), false);
    assert.match(app.host.textContent, /@maxx is not linked to this wallet\. Sign in with X to link it\./);
    assert.ok(app.button("Link X handle"));
  } finally { await app.close(); }
});

// Several handles typed at once: each is asked of the service, those an
// account of this wallet's holds are recovered and linked, and the rest
// are named as not this wallet's.
test("real App: several handles typed after a restore are linked where this wallet holds them, the rest named", async () => {
  const calls = [];
  const names = { ...restoringNames(calls), ownAccount: async handle => { calls.push(["ownAccount", handle]); return handle === "eve" ? null : ACCOUNT[handle]; } };
  const app = await harness({ initiallyActive: "wallet-a", names, seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "@max, bob eve");
    await app.click("Find my tips");
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => call === "recover"), [["recover", "1"], ["recover", "3"]], "each account of this wallet's recovered by its own key");
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max", "bob"));
    assert.match(app.host.textContent, /@eve is not linked to this wallet\. Sign in with X to link it\./);
    assert.doesNotMatch(app.host.textContent, /@max is not linked|@bob is not linked/);
  } finally { await app.close(); }
});

test("real App: the restore's question refuses more handles than a wallet links", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "a b c d e f");
    await app.click("Find my tips");
    assert.match(app.host.textContent, /Enter at most 5 X handles\./);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask");
  } finally { await app.close(); }
});

// Collected by the key alone, a payout owed under a handle this browser
// never knew is brought in, and one still arriving, or credited without the
// service confirming its acknowledgement, keeps its handle collected on
// until the service lets it go.
test("real App: a restore collects what the key is owed under any handle", async () => {
  const calls = [];
  const owed = () => [
    { escrow: "e".repeat(64), handle: "oldname", address: "a".repeat(64), amount: 45, state: "arriving" },
    { escrow: "f".repeat(64), handle: "other", address: "b".repeat(64), amount: 5, state: "credited", acknowledged: true },
    { escrow: "d".repeat(64), handle: "untold", address: "c".repeat(64), amount: 7, state: "credited", acknowledged: false },
  ];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls, { owed }), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "max");
    await app.click("Find my tips");
    await app.emit();
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
    assert.equal(app.metadata.getItem("glass_x_owed"), JSON.stringify([{ handle: "oldname", id: "1" }, { handle: "untold", id: "1" }]), "the handles of payouts not settled are collected on, under the account");
    assert.ok(calls.some(([call, handle]) => call === "collect" && handle === "oldname"));
  } finally { await app.close(); }
});

test("real App: I didn't link one is saved, and the wallet never recovers on its own", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("I didn't link one");
    assert.equal(askedAboutHandle(app), false);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "none");
    await syncing(app, clock)(); await syncing(app, clock)();
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(askedAboutHandle(reloaded), false, "not asked again");
    assert.equal(recovers(calls), 0);
    assert.equal(calls.some(([call]) => call === "collectOwed"), false, "nor collects by key");
  } finally { await reloaded?.close(); }
});

// The accounts the restored keyfile records are recovered by their own
// keys whoever holds their handles now: a typed handle another wallet holds
// is not linked, but the tip paid to an address the account's uploads
// named, and the payouts its key is owed, are still this wallet's.
test("real App: a restore recovers the accounts its keyfile saved though no typed handle is this wallet's", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls, { bound: () => false, saved: () => ["7"] }), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "max");
    await app.click("Find my tips");
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => ["ownAccount", "recover", "collectOwed"].includes(call)), [["ownAccount", "max"], ["recover", "7"], ["collectOwed", "7"]], "the saved account recovered by its key");
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(app.metadata.getItem("glass_x_handle"), null, "nothing linked on the saved account alone");
    assert.match(app.host.textContent, /@max is not linked to this wallet\. Sign in with X to link it\./);
  } finally { await app.close(); }
});

// I didn't link one does not stop the accounts the keyfile saved from
// being recovered, once, after which nothing is asked of the service.
test("real App: I didn't link one still recovers the accounts the keyfile saved, once", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls, { saved: () => ["7", "8"] }), clock: () => Date.now() + clock.later, seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("I didn't link one");
    await syncing(app, clock)();
    await syncing(app, clock)();
    assert.deepEqual(calls.filter(([call]) => ["ownAccount", "recover", "collectOwed"].includes(call)), [["recover", "7"], ["collectOwed", "7"], ["recover", "8"], ["collectOwed", "8"]]);
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
    assert.equal(app.metadata.getItem("glass_x_handle"), null);
  } finally { await app.close(); }
});

// An answer's save is a turn in the wallet's queue, behind work queued
// before it (the wallet's lock, as after a restore). `transact` here holds
// the next metadata transaction after `hold` is set until `release`.
const holdingTransact = () => {
  const turn = { hold: false, release: null };
  turn.transact = (apply) => {
    if (!turn.hold) return Promise.resolve().then(apply);
    turn.hold = false;
    return new Promise((resolve, reject) => { turn.release = () => { turn.release = null; try { resolve(apply()); } catch (e) { reject(e); } }; });
  };
  return turn;
};

// An answer closes the question at once, whatever its save waits behind:
// the page holds it, and it lands when the wallet's turn comes.
test("real App: an answer closes the question at once and lands when the wallet's turn comes", async () => {
  const calls = [];
  const turn = holdingTransact();
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a"), transact: turn.transact });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    turn.hold = true;
    await app.click("I didn't link one");
    assert.ok(turn.release, "the answer's save waits its turn");
    assert.equal(askedAboutHandle(app), false, "closed at once");
    assert.ok(!app.host.querySelector('[role="status"]') && !app.button("Not now"), "nothing waits on screen");
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask", "not saved yet");
    await app.emit();
    assert.equal(askedAboutHandle(app), false, "not asked again while held");
    await app.settle(() => turn.release());
    await app.emit();
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "none", "the answer lands");
    assert.equal(askedAboutHandle(app), false);
    await app.close();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.equal(askedAboutHandle(reloaded), false, "not asked again once it landed");
  } finally { turn.release?.(); if (reloaded) await reloaded.close(); else await app.close(); }
});

// Handles typed are taken up as soon as their answer lands, not a sync
// interval later.
test("real App: typed handles held for the wallet's turn are recovered once they land", async () => {
  const calls = [];
  const turn = holdingTransact();
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a"), transact: turn.transact });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "max");
    turn.hold = true;
    await app.click("Find my tips");
    assert.equal(askedAboutHandle(app), false, "closed at once");
    assert.equal(calls.some(([call]) => call === "ownAccount"), false, "nothing recovered before it lands");
    await app.settle(() => turn.release());
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => call === "ownAccount"), [["ownAccount", "max"]], "recovered on the next refresh");
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
  } finally { turn.release?.(); await app.close(); }
});

// An answer storage refuses says nothing: the page keeps it and each
// refresh tries again until it lands.
test("real App: an answer storage refuses shows nothing and lands on a later refresh", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    app.blockRestoreWrites();
    await app.click("I didn't link one");
    assert.equal(askedAboutHandle(app), false, "closed at once");
    assert.ok(!app.host.querySelector('[role="alert"]'), "nothing said");
    await app.emit();
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask", "not saved while storage refuses");
    assert.equal(askedAboutHandle(app), false, "not asked again while held");
    app.recover();
    await app.emit();
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "none", "lands once storage takes it");
    assert.equal(askedAboutHandle(app), false);
  } finally { await app.close(); }
});

// The page holds the answer, not the wallet: a reload before it lands
// asks again.
test("real App: a reload before a held answer lands asks again", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-a") });
  let reloaded = null;
  try {
    await app.activate("wallet-a"); await app.emit();
    app.blockRestoreWrites();
    await app.fill("X handles", "max");
    await app.click("Find my tips");
    assert.equal(askedAboutHandle(app), false);
    await app.close();
    app.recover();
    reloaded = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), stored: app.stored });
    await reloaded.activate("wallet-a"); await reloaded.emit();
    assert.ok(askedAboutHandle(reloaded), "asked again after a reload");
    assert.equal(savedState(reloaded.metadata.getItem(RESTORE_KEY)), "ask");
    assert.equal(calls.some(([call]) => call === "ownAccount"), false, "nothing recovered for the dropped answer");
  } finally { await reloaded?.close(); }
});

// An answer held for one wallet is never written once another is
// installed, whether its turn was pending or storage refused it: the new
// wallet's question shows as ever.
test("real App: an answer held for a replaced wallet is never written", async () => {
  const calls = [];
  const turn = holdingTransact();
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-b", "wallet-a"), transact: turn.transact });
  try {
    await app.activate("wallet-a"); await app.emit();
    turn.hold = true;
    await app.click("I didn't link one");
    assert.equal(askedAboutHandle(app), false);
    await app.activate("wallet-b");
    await app.emit();
    assert.ok(askedAboutHandle(app), "wallet B is asked");
    await app.settle(() => turn.release());
    await app.emit();
    // Installing B dropped A's metadata: a write of A's answer would
    // make it again.
    assert.equal(app.stored.has(metadataKey("wallet-a", RESTORE_KEY)), false, "not written to A in its turn");
    assert.equal(savedState(app.stored.get(metadataKey("wallet-b", RESTORE_KEY))), "ask", "nor to B");
    assert.ok(askedAboutHandle(app), "B's question still shows");
    app.blockRestoreWrites();
    await app.fill("X handles", "max");
    await app.click("Find my tips");
    assert.equal(askedAboutHandle(app), false);
    await app.activate("wallet-a");
    await app.emit();
    app.recover();
    await app.emit();
    await app.emit();
    assert.equal(app.stored.has(metadataKey("wallet-a", RESTORE_KEY)), false, "B's refused answer is not retried into A");
    assert.equal(calls.some(([call]) => call === "ownAccount"), false, "nor recovered");
  } finally { turn.release?.(); await app.close(); }
});

// A question the restore could not save is held by the page for the
// wallet it was asked for: shown, saying it is not saved, and written as
// soon as storage takes it.
test("real App: a question the restore could not save is shown and saved once storage takes it", async () => {
  const calls = [];
  let held = null;
  const names = {
    ...restoringNames(calls),
    heldAsk: (view) => (held && view?.identity === held.identity && view?.instance === held.instance ? restoreAsked(`install-${view.identity}`) : null),
    forgetAsk: (view) => { if (held && view?.identity === held.identity && view?.instance === held.instance) held = null; },
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a");
    held = app.view();
    app.blockRestoreWrites();
    await app.emit();
    assert.ok(askedAboutHandle(app), "asked though nothing is saved");
    assert.match(app.host.textContent, /This browser could not save this question/);
    assert.equal(app.metadata.getItem(RESTORE_KEY), null);
    app.recover();
    await app.emit({ type: "balance_update" }, 310);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask", "saved once storage takes it");
    assert.equal(held, null, "held no more");
    assert.ok(askedAboutHandle(app));
    assert.doesNotMatch(app.host.textContent, /This browser could not save this question/);
  } finally { await app.close(); }
});

// A wallet restored again over an earlier restore of itself is asked
// afresh: an answer the earlier restore saved ("I didn't link one") settles
// only that restore's question, so the new one, held unsaved, is shown,
// kept through every refresh, and saved once storage takes it.
test("real App: an earlier restore's answer does not settle a later restore's question", async () => {
  const calls = [];
  let held = null;
  const names = {
    ...restoringNames(calls),
    heldAsk: (view) => (held && view?.identity === held.identity && view?.instance === held.instance ? restoreAsked(`install-${view.identity}`) : null),
    forgetAsk: (view) => { if (held && view?.identity === held.identity && view?.instance === held.instance) held = null; },
  };
  const app = await harness({ initiallyActive: "wallet-a", names, seed: ({ stored }) => stored.set(metadataKey("wallet-a", RESTORE_KEY), restoreSaved({ state: "none", install: "install-earlier" })) });
  try {
    await app.activate("wallet-a");
    held = app.view();
    app.blockRestoreWrites();
    await app.emit();
    assert.ok(askedAboutHandle(app), "the new restore's question is asked");
    await app.emit({ type: "balance_update" }, 310);
    assert.ok(askedAboutHandle(app), "and still asked after a refresh");
    assert.ok(held, "still held");
    app.recover();
    await app.emit({ type: "balance_update" }, 310);
    assert.equal(savedState(app.metadata.getItem(RESTORE_KEY)), "ask", "saved once storage takes it");
    assert.ok(askedAboutHandle(app));
  } finally { await app.close(); }
});

// The sync goes by the same question the page shows: a later restore's
// question, held unsaved, stands over the recovery an earlier restore of
// the wallet saved as owed, so nothing is recovered for that earlier
// handle until the user answers the question shown.
test("real App: a later restore's question held unsaved stops an earlier restore's recovery", async () => {
  const calls = [];
  // Held for the restored wallet's session from the first: the restore
  // asked before the page's first sync.
  let held = true;
  const clock = { later: 0 };
  const names = {
    ...restoringNames(calls),
    heldAsk: (view) => (held && view?.identity === "wallet-a" ? restoreAsked(`install-${view.identity}`) : null),
    forgetAsk: (view) => { if (view?.identity === "wallet-a") held = false; },
  };
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + clock.later, seed: ({ stored }) => stored.set(metadataKey("wallet-a", RESTORE_KEY), restoreSaved({ state: "owed", handles: ["old"], install: "install-earlier" })) });
  try {
    app.blockRestoreWrites();
    await app.activate("wallet-a");
    await app.emit();
    assert.ok(askedAboutHandle(app), "the new restore's question is shown");
    await syncing(app, clock)(); await syncing(app, clock)();
    assert.ok(askedAboutHandle(app), "and still asked");
    assert.deepEqual(calls.filter(([call]) => ["recover", "collectOwed", "ownAccount"].includes(call)), [], "nothing recovered for the earlier handle");
  } finally { await app.close(); }
});

// An answer an earlier restore saved stands only under that restore's
// keyfile instance. Another tab's restore of the same wallet made a new one,
// and the question it asked is held in that tab alone (it could not be
// saved): this tab, holding no question, neither shows the earlier answer
// nor recovers, collects or tops up for its handle.
test("real App: an earlier restore's saved answer does nothing once the wallet is installed again", async () => {
  const calls = [];
  const clock = { later: 0 };
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), clock: () => Date.now() + clock.later, seed: ({ stored }) => {
    stored.set(metadataKey("wallet-a", RESTORE_KEY), restoreSaved({ state: "owed", handles: ["old"], install: "install-earlier" }));
  } });
  try {
    await app.activate("wallet-a");
    await app.emit();
    await syncing(app, clock)(); await syncing(app, clock)();
    assert.equal(askedAboutHandle(app), false, "no question stands here");
    assert.deepEqual(calls.filter(([call, handle]) => ["recover", "collectOwed", "ownAccount"].includes(call) || handle === "old"), [], "nothing recovered for the earlier handle");
    assert.equal(app.metadata.getItem("glass_x_handle"), null);
  } finally { await app.close(); }
});

// A recovery that answers after the user linked another handle keeps the
// newer link: the typed handle is linked beside it.
test("real App: a recovery answering after another link keeps that link", async () => {
  const calls = [];
  let release = null;
  const gate = new Promise((resolve) => { release = resolve; });
  const names = { ...restoringNames(calls), collectOwed: async () => { calls.push(["collectOwed"]); await gate; return []; } };
  // (`ownAccount` names @max's account.)
  const app = await harness({ initiallyActive: "wallet-a", names, seed: seedAsked("wallet-a") });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.fill("X handles", "max");
    await app.click("Find my tips");
    await app.settle(() => {
      app.stored.set(metadataKey(app.metadata.identity, "glass_x_handle"), entries("newer"));
      release();
    });
    await app.emit();
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("newer", "max"), "the newer link stays, the typed one linked beside it");
    assert.equal(app.metadata.getItem(RESTORE_KEY), null, "done");
  } finally { await app.close(); }
});

// The answer is bound to the wallet it was given for: one whose save waits
// while another wallet is installed is refused, and neither wallet's
// question is answered by it.
test("real App: an answer for one wallet is not applied to another installed meanwhile", async () => {
  const calls = [];
  let hold = false, release = null;
  const app = await harness({ initiallyActive: "wallet-a", names: restoringNames(calls), seed: seedAsked("wallet-b", "wallet-a"), transact(apply) {
    if (!hold) return Promise.resolve().then(apply);
    hold = false;
    return new Promise((resolve, reject) => { release = () => { try { resolve(apply()); } catch (e) { reject(e); } }; });
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(askedAboutHandle(app));
    await app.fill("X handles", "max");
    hold = true;
    await app.click("Find my tips");
    assert.ok(release, "the answer's save waits its turn");
    await app.activate("wallet-b");
    await app.settle(() => release());
    await app.emit();
    assert.equal(savedState(app.stored.get(metadataKey("wallet-b", RESTORE_KEY))), "ask", "wallet B's question is its own");
    assert.ok(askedAboutHandle(app), "and is asked");
    assert.equal(app.metadata.getItem("glass_x_handle"), null);
    assert.equal(recovers(calls), 0, "nothing is recovered for either wallet");
  } finally { await app.close(); }
});

// The handle a link leaves is saved as owed before the link is cleared,
// in one transaction: a quota error on the owed list keeps the link, so the
// next sync still collects there, and its top-up, refused again, unlinks
// again: never neither record.
test("real App: a handle that moves stays linked until it is saved as owed", async () => {
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => {
      calls.push(["collect", handle]);
      return [{ escrow: "e".repeat(64), address: "a".repeat(64), amount: 35, state: "arriving" }];
    },
    // Another wallet holds @max now.
    topUp: async handle => { calls.push(["topUp", handle]); throw Object.assign(new Error("key"), { namesCode: "key" }); },
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  const sync = async () => { later += 60 * 60 * 1000; await app.emit(); };
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls, [["collect", "max"], ["topUp", "max"]]);
    assert.equal(app.metadata.getItem("glass_x_owed"), null, "the owed list could not be saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"), "so the link is kept");
    // The next sync collects on the handle still linked, and saves the
    // unlink once its top-up is refused again, now that it can.
    app.recover();
    await sync();
    assert.equal(app.metadata.getItem("glass_x_owed"), entries("max"));
    assert.equal(app.metadata.getItem("glass_x_handle"), "[]");
    assert.deepEqual(calls.slice(2), [["collect", "max"], ["topUp", "max"]], "collected on while still linked");
    await sync();
    assert.deepEqual(calls.slice(4), [["collect", "max"]], "and as owed, with no more top-ups");
  } finally { await app.close(); }
});

// The X sign-in coming back to this tab for @max: the app opens the claim
// over the wallet and links and claims at once. `names` is the service's
// side, each call recorded in `calls`.
// `mark`: the sign-in's mark, by default begun for wallet A as this
// harness's wallet is (its view, `A_VIEW`: the same identity and keyfile
// instance), at the names service the harness configures unless it names
// another (`names`). `service`: the names origin a link from elsewhere names (by
// default, with no mark, the one the harness configures).
// Wallet A's view as the harness opens it, in any metadata generation.
const A_VIEW = makeView("wallet-a", "copy-1", null);
async function signedInAs(handle, { id = ACCOUNT[handle] ?? "1", names, seed = () => {}, clock, stored, blockRegistryWrites = false, mark = { view: A_VIEW }, service = mark ? null : NAMES_ORIGIN, faucet = null }) {
  window.history.replaceState(null, "", `/#names=signed_in&code=AbCdEfGh12345&handle=${handle}&id=${id}${service ? `&service=${encodeURIComponent(service)}` : ""}`);
  return harness({ initiallyActive: "wallet-a", names, clock, stored, blockRegistryWrites, faucet, seed(context) {
    context.metadata.activate("wallet-a");
    context.session.setItem("glass_names_sign_in", JSON.stringify(mark && { names: NAMES_ORIGIN, ...mark }));
    seed(context);
  } });
}

// `payout.credited`, read as each collection is made: whether the claim's
// payout is in the wallet yet.
function claimingNames(calls, payout = { credited: true }) {
  const escrow = "e".repeat(64);
  return {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    register: async () => { calls.push(["register"]); return { account: { handle: "max" } }; },
    topUp: async handle => { calls.push(["topUp", handle]); },
    // Waiting for @max until the claim is answered, then listed with its
    // payout (until a collection acknowledges it credited, where the test
    // asks for that: `acknowledges`); none for any other handle.
    waitingTips: async handle => {
      calls.push(["waitingTips", handle]);
      if (handle !== "max" || payout.acknowledged) return [];
      return calls.some(c => c[0] === "claimed") ? [{ escrow, amount: 35, state: "claimed", payout: { to: "a".repeat(64), amount: 35, coin: "c".repeat(64) } }] : [{ escrow, amount: 35, state: "waiting" }];
    },
    // Answered after the wallet's first sync has collected.
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      await new Promise(resolve => setTimeout(resolve, 100));
      calls.push(["claimed", handle]);
      return { attempts: [{ escrow, amount: 35, claimed: 35, address: "a".repeat(64) }], payouts: [] };
    },
    // The wallet credits the claim's handoff as it claims; its collection
    // is what tells the service so (`received`).
    collect: async handle => {
      calls.push(["collect", handle]);
      const claimed = calls.some(c => c[0] === "claimTips");
      if (claimed && payout.credited && payout.acknowledges) payout.acknowledged = true;
      return claimed ? [{ escrow, address: "a".repeat(64), amount: 35, state: payout.credited ? "credited" : "arriving" }] : [];
    },
  };
}

// A claim's payout is credited as the claim takes its handoff, and the
// service is told so by the next collection: that runs right after the
// claim, not a sync interval later, so the payout does not stay listed
// for as long as the page is open without a reload.
test("real App: a claim's payout is collected, and so acknowledged, right after the claim", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls) });
  try {
    await app.activate("wallet-a"); await app.emit();
    const claimed = calls.findIndex(c => c[0] === "claimed");
    assert.ok(claimed >= 0, "claimed");
    assert.ok(calls.slice(claimed).some(c => c[0] === "collect" && c[1] === "max"), `collected after the claim: ${JSON.stringify(calls)}`);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A payout still arriving after the claim (its coin pending its sigil) is
// collected again on a refresh seconds later (`PAYOUT_CHECK_MS`), until it
// is credited: the wallet event of its landing brings the acknowledgement,
// not a later sync interval. The service lists the payout no more once it
// is acknowledged, so the quicker listing that follows a claim
// (`TIP_WATCH_MS`) collects nothing more either.
test("real App: a payout arriving after a claim is collected within seconds until credited", async () => {
  const calls = [];
  const payout = { credited: false, acknowledges: true };
  const names = claimingNames(calls, payout);
  let later = 0;
  const app = await signedInAs("max", { names, clock: () => Date.now() + later });
  const collected = () => calls.filter(c => c[0] === "collect").length;
  try {
    await app.activate("wallet-a"); await app.emit();
    let before = collected();
    later += 6000; await app.emit();
    assert.equal(collected(), before + 1, "collected again while arriving");
    before = collected();
    await app.emit();
    assert.equal(collected(), before, "at most every few seconds");
    // It lands: the next refresh credits it and stops asking.
    payout.credited = true;
    later += 6000; await app.emit();
    assert.equal(collected(), before + 1, "credited, and so acknowledged");
    before = collected();
    later += 6000; await app.emit();
    assert.equal(collected(), before, "nothing more until the next sync interval");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claimed tip whose payout is still on its way shows in Activity, with
// the claim's dialog closed, as an Arriving row under Pending's waiting on
// others; the row goes once the wallet credits the payout.
test("real App: a tip on its way after the claim shows in Activity as Arriving until credited", async () => {
  const calls = [];
  const payout = { credited: false, acknowledges: true };
  let later = 0;
  const app = await signedInAs("max", { names: claimingNames(calls, payout), clock: () => Date.now() + later });
  const arriving = () => rowOf(app, /Claimed · paying out/);
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /1 tip, .*arriving/);
    await app.click("Close Claim tips");
    assert.ok(arriving(), "shown with the dialog closed");
    assert.match(arriving().textContent, /Tip via @max/);
    assert.match(arriving().textContent, /Arriving/);
    payout.credited = true;
    later += 6000; await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.equal(arriving(), undefined, "gone once credited");
    assert.match(app.host.textContent, /Your tips arrived/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Right after a link, the sync lists the handle's tips every few seconds
// (`TIP_WATCH_MS`), not a sync interval later: a tip that reaches the tip
// service just after the claim looked is claimed, and shown arriving,
// within seconds.
test("real App: a tip reaching the service just after the link is claimed within seconds", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  // Its payout is not in yet: listed, and collected as arriving.
  names.collect = async handle => {
    calls.push(["collect", handle]);
    return [...names.tips].filter(([, t]) => t.state === "claimed").map(([escrow, t]) => ({ escrow, handle, address: "a".repeat(64), coin: "c".repeat(64), amount: t.amount, state: "arriving" }));
  };
  let later = 0;
  const app = await signedInAs("max", { names, clock: () => Date.now() + later });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(claims(calls), 0, "nothing to claim yet");
    await app.click("Close Claim tips");
    names.tips.set("e".repeat(64), { amount: 35, state: "waiting" });
    later += 5000; await app.emit();
    assert.equal(claims(calls), 1, "claimed by the sync within seconds");
    await app.emit({ type: "balance_update" }, 50);
    assert.ok(rowOf(app, /Claimed · paying out/), "shown arriving in Activity");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// After a reload, a tip this wallet claimed before whose payout the service
// still lists is shown arriving again, though no claim is made.
test("real App: a payout the service still lists shows as Arriving after a reload", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  names.tips.set("e".repeat(64), { amount: 35, state: "claimed" });
  names.collect = async handle => { calls.push(["collect", handle]); return [{ escrow: "e".repeat(64), handle, address: "a".repeat(64), coin: "c".repeat(64), amount: 35, state: "arriving" }]; };
  const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.equal(claims(calls), 0, "nothing claimed again");
    assert.ok(rowOf(app, /Claimed · paying out/), "shown arriving in Activity");
    // Once the wallet holds the payout's coin, not in the balance until its
    // sigil lands, it lists the coin itself (by another value than the
    // payout's coin id), paid to the address the claim named: that row is
    // the tip's one row, named as the tip.
    app.wallet.getHistory = async () => ({ requested: app.book.requested, sentRequests: app.book.sent, receivedRequests: app.book.received, contacts: app.book.contacts, introductions: app.book.introductions, paidIntroduced: app.book.paidIntroduced, publicationFailure: null, transfers: [{ id: `incoming-${"d".repeat(64)}`, coin: "d".repeat(64), direction: "INCOMING", status: "PRECONFIRMED", type: "TRANSFER", amount: 35, counterparty: "a".repeat(64), memo: "Not yet in balance", created: null }] });
    await app.emit(); await app.emit({ type: "balance_update" }, 50);
    assert.equal(Boolean(rowOf(app, /Claimed · paying out/)), false, "no second row for the tip");
    const kept = rowOf(app, /Not yet in balance/);
    assert.ok(kept, "the wallet's row for the coin");
    assert.match(kept.textContent, /Tip via @max/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The tip service for @max as the claim and the sync see it: `tips`, the
// escrows it holds (`{ amount, state }`), each listed waiting until a claim
// of it is accepted (`answer`, by escrow: by default it is), then with its
// payout until a collection credits and acknowledges it. A claim waits for
// `hold`, when a test sets one.
function heldTipNames(calls, { answer = () => null } = {}) {
  const tips = new Map();
  const names = {
    tips, hold: null,
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    register: async () => { calls.push(["register"]); return { account: { handle: "max" } }; },
    topUp: async handle => { calls.push(["topUp", handle]); },
    waitingTips: async handle => {
      calls.push(["waitingTips", handle]);
      return [...tips].filter(([, t]) => !t.acknowledged).map(([escrow, t]) => ({
        escrow, amount: t.amount, state: t.state, ...(t.tippedAt !== undefined ? { tipped_at: t.tippedAt } : {}),
        payout: t.state === "claimed" ? { to: "a".repeat(64), amount: t.amount, coin: "c".repeat(64) } : null,
      }));
    },
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      if (names.hold) await names.hold;
      const attempts = [];
      for (const [escrow, t] of tips) {
        if (t.state !== "waiting") continue;
        const refused = answer(escrow);
        if (!refused) t.state = "claimed";
        attempts.push({ escrow, amount: t.amount, address: "a".repeat(64), claimed: refused ? null : t.amount, error: refused?.error ?? null, namesCode: refused?.namesCode ?? null });
      }
      return { attempts, payouts: [] };
    },
    collect: async handle => {
      calls.push(["collect", handle]);
      const payouts = [];
      for (const [escrow, t] of tips) {
        if (t.state !== "claimed" || t.acknowledged) continue;
        t.acknowledged = true;
        payouts.push({ escrow, handle, address: "a".repeat(64), coin: "c".repeat(64), amount: t.amount, state: "credited", acknowledged: true });
      }
      return payouts;
    },
  };
  return names;
}
const claims = calls => calls.filter(c => c[0] === "claimTips").length;

// Received tips in Activity (web/README.md, Activity): a received payment
// at an address the wallet handed the tip service for an X account
// (`tipVia`, from its own history) reads "Tip via @handle" under the handle
// kept for that account, "Claimed" below for a claim's payout; any other
// stays "Received". The sender is never shown.
const receivedRow = (coin, id, tipVia = null) => ({ id: String(id), direction: "INCOMING", amount: 35, status: "COMPLETED", counterparty: "a".repeat(64), coin, type: "TRANSFER", tipVia });
const rowOf = (app, pattern) => [...app.host.querySelectorAll("li")].find(li => pattern.test(li.textContent));

test("real App: a claimed tip's payment reads Tip via @handle, an ordinary one Received", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  names.tips.set("e".repeat(64), { amount: 35, state: "waiting" });
  const app = await signedInAs("max", { names });
  app.wallet.getHistory = async () => ({ transfers: [receivedRow("c".repeat(64), 2, { account: "1", claimed: true }), receivedRow("b".repeat(64), 1)], requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    await app.click("Close Claim tips");
    await app.emit({ type: "balance_update" }, 50);
    const tip = rowOf(app, /Tip via @max/);
    assert.ok(tip, `a tip row: ${app.host.textContent}`);
    assert.match(tip.textContent, /Claimed/);
    const plain = [...app.host.querySelectorAll("li")].filter(li => /^Received/.test(li.textContent));
    assert.equal(plain.length, 1, "the other payment stays Received");
    assert.doesNotMatch(plain[0].textContent, /Tip via|Claimed/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claimed tip shows when it was sent (the service's `tipped_at`, kept in
// this browser by the payout's address, `glass_x_tip_sent`), not when it
// was claimed: on its way, and once the wallet lists its payout, which
// stays placed by its arrival (tips.test.mjs covers the times refused).
test("real App: a claimed tip shows when it was sent, not when it was claimed", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  const sentAt = Math.floor(Date.now() / 1000) - 3 * 24 * 3600;
  names.tips.set("e".repeat(64), { amount: 35, state: "waiting", tippedAt: sentAt });
  // Its payout is not in yet: collected as arriving.
  names.collect = async handle => { calls.push(["collect", handle]); return [{ escrow: "e".repeat(64), handle, address: "a".repeat(64), coin: "c".repeat(64), amount: 35, state: "arriving" }]; };
  const app = await signedInAs("max", { names });
  const history = transfers => { app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null }); };
  history([]);
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    await app.click("Close Claim tips");
    await app.emit({ type: "balance_update" }, 50);
    const arriving = rowOf(app, /Claimed · paying out/);
    assert.ok(arriving, `shown arriving: ${app.host.textContent}`);
    assert.match(arriving.textContent, /3 days ago/);
    const saved = JSON.parse(app.stored.get(metadataKey("wallet-a", "glass_x_tip_sent")));
    assert.equal(saved["a".repeat(64)].at, sentAt, "kept by the payout's address");
    // Credited: the wallet's row for it, received just now, shows the sent time.
    history([{ ...receivedRow("d".repeat(64), 2, { account: "1", claimed: true }), created: new Date().toISOString() }, { ...receivedRow("b".repeat(64), 1), counterparty: "f".repeat(64), created: new Date().toISOString() }]);
    await app.emit(); await app.emit({ type: "balance_update" }, 50);
    const tip = rowOf(app, /Tip via @max/);
    assert.ok(tip, `a tip row: ${app.host.textContent}`);
    assert.match(tip.textContent, /3 days ago/);
    const plain = [...app.host.querySelectorAll("li")].find(li => /^Received/.test(li.textContent));
    assert.match(plain.textContent, /just now/, "any other payment shows its arrival");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: a payout collected under an owed handle is labelled with that handle", async () => {
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    topUp: async handle => { calls.push(["topUp", handle]); },
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return []; },
    claimTips: async () => ({ attempts: [], payouts: [] }),
    collect: async handle => {
      calls.push(["collect", handle]);
      return handle === "olddave" ? [{ escrow: "e".repeat(64), handle, address: "a".repeat(64), coin: "d".repeat(64), amount: 35, state: "credited", acknowledged: true }] : [];
    },
  };
  const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
    metadata.setItem("glass_x_owed", entries("olddave"));
  } });
  app.wallet.getHistory = async () => ({ transfers: [receivedRow("d".repeat(64), 1, { account: "6", claimed: true })], requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.ok(calls.some(c => c[0] === "collect" && c[1] === "olddave"), "collected for the owed handle");
    assert.match(app.host.textContent, /Tip via @olddave/);
    assert.doesNotMatch(app.host.textContent, /Tip via @max/);
  } finally { await app.close(); }
});

// The labels come from the wallet's history and the handles saved with it,
// not from anything this page saw: a fresh page labels a direct tip to a
// linked handle (no "Claimed"), and one for an account this browser keeps
// no handle for "Tip via X".
test("real App: received tips are labelled after a reload, a direct one unclaimed, an unknown account Tip via X", async () => {
  const names = { refresh: async () => [], list: async () => ({ tips: [] }), status: async () => ({ max_bundles: 4 }), collect: async () => [], topUp: async () => {}, waitingTips: async () => [], claimTips: async () => ({ attempts: [], payouts: [] }) };
  const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  app.wallet.getHistory = async () => ({ transfers: [receivedRow("d".repeat(64), 2, { account: "1", claimed: false }), receivedRow("e".repeat(64), 1, { account: "99", claimed: true })], requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    const direct = rowOf(app, /Tip via @max/);
    assert.ok(direct, app.host.textContent);
    assert.doesNotMatch(direct.textContent, /Claimed/);
    const unknown = rowOf(app, /Tip via X/);
    assert.ok(unknown, app.host.textContent);
    assert.match(unknown.textContent, /Claimed/);
  } finally { await app.close(); }
});

// With a handle linked, Received showing nothing offers no link.
test("real App: Received with nothing received and a handle linked offers no Link your X account", async () => {
  const app = await harness({ initiallyActive: "wallet-a", names: heldTipNames([]), seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  const transfers = [{ id: "1", coin: "out", direction: "OUTGOING", counterparty: "someone", amount: 4, status: "COMPLETED", memo: "OUTGOING PAYMENT", created: "2026-11-20T00:00:00.000Z" }];
  app.wallet.getHistory = async () => ({ transfers, requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Activity");
    await filterActivity(app, "Received");
    assert.match(app.host.textContent, /No received payments yet/);
    assert.equal(app.button("Link your X account"), undefined, "a handle is linked");
  } finally { await app.close(); }
});

// Contacts' own card lists every linked handle, each opening its own
// claim, and offers another link only until the cap; Settings lists none.
test("real App: Contacts lists each linked handle and offers another until the cap", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  const five = ["max", "bob", "bea", "newer", "new"];
  for (const [count, offered] of [[2, true], [5, false]]) {
    const app = await harness({ initiallyActive: "wallet-a", names, seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_x_handle", entries(...five.slice(0, count)));
    } });
    try {
      await app.activate("wallet-a"); await app.emit();
      await app.click("Settings");
      assert.doesNotMatch(app.host.textContent, /X handles|@max|Link another/, "Settings has no X handles");
      await app.click("Contacts");
      const you = app.host.querySelector('section[aria-label="You"]');
      assert.deepEqual([...you.querySelectorAll("button")].map(button => button.getAttribute("aria-label")),
        ["Share my contact", ...five.slice(0, count).map(handle => `@${handle}`), ...(offered ? ["Link another X handle"] : [])], `${count} linked`);
      assert.match(you.textContent, /Tips to your X handles come here/);
      assert.equal(!!app.button("Link your X account"), false, "a handle is linked");
      if (count === 2) {
        calls.length = 0;
        await app.click("@bob");
        await app.emit();
        assert.ok(calls.some(c => c[0] === "waitingTips" && c[1] === "bob"), "the chip opens that handle's claim");
      }
    } finally { await app.close(); }
  }
});

// Linking pays nothing by itself (web/README.md, Claim): the outcome of a
// link points to the faucet while its campaign takes X sign-ins, for a
// wallet with no faucet claim of its own, with Get coins doing what
// Home’s does.
const CAMPAIGN = { issuer: "https://faucet.test", today: 20771, campaign: { start: 20771, days: 14 }, places: 3, token_keys: [{ day: 0, key: "k0" }, { day: 20772, key: "k1" }] };
const campaignFaucet = (status = CAMPAIGN) => ({ status, providers: ["github", "x"] });
const faucetPrompt = app => [...app.host.querySelectorAll("section")].find(section => section.textContent.includes(FAUCET_AFTER_LINK));

test("real App: a link's outcome offers the faucet while a campaign runs, and its Get coins opens the faucet page", async () => {
  for (const waiting of [false, true]) {
    const calls = [];
    const names = heldTipNames(calls);
    if (waiting) names.tips.set("e".repeat(64), { amount: 35, state: "waiting" });
    // The faucet's status is read once the wallet shows, as on a page
    // just loaded: what its claim tokens leave is read for that wallet.
    const app = await signedInAs("max", { names, faucet: campaignFaucet(null) });
    try {
      await app.activate("wallet-a"); await app.emit();
      await app.faucetStatus(CAMPAIGN); await app.emit();
      assert.ok(calls.some(c => c[0] === "register"), "the sign-in was registered");
      assert.match(app.host.textContent, waiting ? /1 tip, ₿ 35, arriv/ : /No tips are waiting for @max\./);
      const prompt = faucetPrompt(app);
      assert.ok(prompt, `the prompt shows: ${app.host.textContent}`);
      assert.equal(app.faucetPages.length, 0);
      await app.click([...prompt.querySelectorAll("button")].find(button => button.textContent === "Get coins"));
      assert.equal(app.faucetPages.length, 1, "Get coins opens the faucet page, as Home’s does");
      assert.match(app.host.textContent, /Faucet opened in a new tab/);
      assert.equal(app.button("Close Claim tips"), undefined, "and closes the dialog");
      assert.deepEqual(app.faucetSubmissions, [], "it pays nothing by itself");
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  }
});

test("real App: no faucet prompt without a faucet, a campaign or its status, after a failed link, or for a wallet that claimed", async () => {
  // `status`: the faucet's, read once the wallet shows (none: never read).
  const cases = [
    ["no faucet", false, CAMPAIGN, {}],
    ["no campaign", true, { ...CAMPAIGN, campaign: null }, {}],
    ["no sign-in claims", true, { ...CAMPAIGN, token_keys: [] }, {}],
    ["its status not read", true, null, {}],
    ["a failed link", true, CAMPAIGN, { fail: true }],
    ["a wallet that signed in for the campaign", true, CAMPAIGN, { enrolled: true }],
  ];
  for (const [why, hasFaucet, status, { fail = false, enrolled = false }] of cases) {
    const calls = [];
    const names = heldTipNames(calls);
    if (fail) names.register = async () => { calls.push(["register"]); throw Object.assign(new Error("down"), { namesCode: "server" }); };
    const app = await signedInAs("max", { names, faucet: hasFaucet ? campaignFaucet(null) : null, seed({ stored }) {
      if (enrolled) stored.set("glass_faucet_tokens", JSON.stringify({ owner: "wallet", issuer: CAMPAIGN.issuer, held: { x: { campaign: CAMPAIGN.campaign.start, key: "k0", tokens: [] } } }));
    } });
    try {
      await app.activate("wallet-a"); await app.emit();
      if (status) { await app.faucetStatus(status); await app.emit(); }
      assert.ok(app.button("Close Claim tips"), `${why}: the dialog is open`);
      assert.match(app.host.textContent, fail ? /Retry/ : /No tips are waiting for @max\./, why);
      if (enrolled) assert.equal(app.faucetState().claims?.enrolled, true, "the tokens kept say so");
      assert.equal(faucetPrompt(app), undefined, `${why}: ${app.host.textContent}`);
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  }
});

// A Settings row's claim checks a handle linked before: no link was made.
test("real App: a linked handle's check from Contacts does not offer the faucet", async () => {
  const calls = [];
  const app = await harness({ initiallyActive: "wallet-a", names: heldTipNames(calls), faucet: campaignFaucet(null), seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.faucetStatus(CAMPAIGN); await app.emit();
    assert.equal(app.faucetState().claims?.enrolled, false, "a wallet with no claim");
    await app.click("Contacts");
    await app.click("@max");
    await app.emit();
    assert.match(app.host.textContent, /No tips are waiting for @max\./);
    assert.equal(faucetPrompt(app), undefined, app.host.textContent);
  } finally { await app.close(); }
});

test("real App: the linked handle's chip on Contacts and the settled claim point to Activity", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /No tips are waiting for @max\..*Received tips show in Activity\./);
    await app.click("Close Claim tips");
    await app.click("Contacts");
    assert.ok(app.host.querySelector('section[aria-label="You"]').contains(app.button("@max")), "the linked handle's chip on the card");
    assert.doesNotMatch(app.host.textContent, /check for waiting ones/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A tip sent to @max before it was linked, that the tip service did not
// hold yet when the claim looked (the sender's row still "On its way to
// the tip service"): the claim says none is waiting, and that one just sent
// comes by itself. Once the service holds it, the next tips' sync of the
// wallet, with no dialog opened, claims it, collects its payout and says
// "Your tips arrived"; nothing is claimed twice.
test("real App: a tip held for the linked handle after its claim is claimed by the sync", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  let later = 0;
  const app = await signedInAs("max", { names, clock: () => Date.now() + later });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /No tips are waiting for @max\. A tip just sent can take a minute to show up; it will arrive here by itself\./);
    assert.equal(claims(calls), 0, "nothing to claim yet");
    await app.click("Close Claim tips");
    // The tip service takes the tip into its custody.
    names.tips.set("e".repeat(64), { amount: 35, state: "waiting" });
    later += 25 * 1000; await app.emit();
    assert.equal(claims(calls), 1, "claimed by the sync");
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /Your tips arrived/);
    assert.doesNotMatch(app.host.textContent, /1 tip, /, "no dialog opens by itself");
    for (let i = 0; i < 3; i++) { later += 25 * 1000; await app.emit(); }
    assert.equal(claims(calls), 1, "and never claimed again");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// One claim at a time per wallet: a sync due while the dialog's claim is
// still waiting for its answer does not claim the same tips beside it.
test("real App: the sync does not claim while the dialog's claim is in flight", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  let release;
  names.hold = new Promise(resolve => { release = resolve; });
  names.tips.set("e".repeat(64), { amount: 35, state: "waiting" });
  let later = 0;
  const app = await signedInAs("max", { names, clock: () => Date.now() + later });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(claims(calls), 1, "the dialog claims");
    later += 25 * 1000; await app.emit();
    assert.equal(claims(calls), 1, "the sync leaves the claim in flight alone");
    names.hold = null; release();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arrived/);
    later += 25 * 1000; await app.emit();
    assert.equal(claims(calls), 1, "nothing claimed twice");
  } finally { release(); await app.close(); window.history.replaceState(null, "", "/"); }
});

// A tip whose claim fails is not claimed again on every sync: one the
// service refused for good (`expired`) is left alone at once, and one whose
// outcome is unknown (each such claim takes a fresh address) is tried a
// bounded number of times, further apart each time.
test("real App: the sync's claims of a failing tip are bounded", async () => {
  for (const [refusal, most] of [[{ namesCode: "expired", error: "expired" }, 1], [{ namesCode: "refused", error: "The tip service failed" }, 5]]) {
    const calls = [];
    const names = heldTipNames(calls, { answer: () => refusal });
    let later = 0;
    const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + later, seed({ metadata }) {
      metadata.activate("wallet-a");
      metadata.setItem("glass_x_handle", entries("max"));
    } });
    try {
      names.tips.set("e".repeat(64), { amount: 35, state: "waiting" });
      await app.activate("wallet-a"); await app.emit();
      assert.equal(claims(calls), 1, `${refusal.namesCode}: claimed once`);
      later += 25 * 1000; await app.emit();
      assert.equal(claims(calls), 1, "not again on the very next sync");
      const syncs = most > 1 ? 25 : 5;
      for (let i = 0; i < syncs; i++) { later += 60 * 1000; await app.emit(); }
      assert.equal(claims(calls), most, `${refusal.namesCode}: claimed at most ${most} times`);
      assert.equal(calls.filter(c => c[0] === "waitingTips").length, syncs + 2, "listed once on every sync");
    } finally { await app.close(); }
  }
});

// Nothing is listed for claiming while no handle is linked.
test("real App: no handle linked, the sync lists no waiting tips", async () => {
  const calls = [];
  const names = heldTipNames(calls);
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, clock: () => Date.now() + later });
  try {
    await app.activate("wallet-a"); await app.emit();
    for (let i = 0; i < 3; i++) { later += 25 * 1000; await app.emit(); }
    assert.deepEqual(calls.filter(c => c[0] === "waitingTips" || c[0] === "claimTips"), []);
  } finally { await app.close(); }
});

// A sign-in whose login expired comes back to the wallet as
// `#names=expired`: the claim opens saying so, with Try again, which starts
// the sign-in afresh, and nothing is registered or claimed.
test("real App: an expired X sign-in opens the claim with Try again", async () => {
  const calls = [];
  window.history.replaceState(null, "", "/#names=expired");
  const names = { ...claimingNames(calls), loginUrl: async () => { calls.push(["loginUrl"]); return "https://names.test/login"; } };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /That sign-in expired or was used already\. Sign in again\./);
    assert.ok(app.button("Try again"), "the sign-in is offered again");
    assert.equal(window.location.hash, "", "the outcome is taken out of the address bar");
    assert.deepEqual(calls.filter(([call]) => call === "register" || call === "claimTips"), [], "nothing registered or claimed");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim's tips are confirmed by the wallet's collection of their payouts,
// not from Activity's page of the newest payments: 21 tips, each credited,
// with a newer payment besides, all arrive, though Activity shows only 20.
test("real App: every tip of a claim arrives, however few of its payments Activity shows", async () => {
  const calls = [];
  const tips = Array.from({ length: 21 }, (_, i) => ({ escrow: String(i).padStart(64, "e"), address: String(i).padStart(64, "a") }));
  const names = {
    ...claimingNames(calls),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return tips.map(({ escrow }) => ({ escrow, amount: 1, state: "waiting" })); },
    claimTips: async handle => { calls.push(["claimTips", handle]); return { attempts: tips.map(({ escrow, address }) => ({ escrow, amount: 1, claimed: 1, address })), payouts: [] }; },
    collect: async handle => {
      calls.push(["collect", handle]);
      return calls.some(c => c[0] === "claimTips") ? tips.map(({ escrow, address }) => ({ escrow, handle, address, amount: 1, state: "credited", acknowledged: true })) : [];
    },
  };
  const app = await signedInAs("max", { names });
  const received = (counterparty, id) => ({ id: String(id), direction: "INCOMING", amount: 1, status: "COMPLETED", counterparty, type: "TRANSFER" });
  // Newest first: an unrelated payment, then the tips' sweeps.
  const history = [received("b".repeat(64), 100), ...tips.map(({ address }, i) => received(address, i))];
  app.wallet.getHistory = async (limit = 20) => ({ transfers: history.slice(0, limit), requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(calls.some(c => c[0] === "claimTips"), "claimed");
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /21 tips, .*arrived/);
    assert.doesNotMatch(app.host.textContent, /arriving/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Another copy of the wallet may issue the same next address and be paid
// there: a completed payment to a claim's address is no sign of its tip.
// Only the wallet crediting the tip's own payout (by its coin) is.
test("real App: an unrelated payment to a claim's address does not mark its tip arrived", async () => {
  const calls = [];
  const escrow = "e".repeat(64);
  const address = "a".repeat(64);
  const names = {
    ...claimingNames(calls, { credited: false }),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return [{ escrow, amount: 4, state: "waiting" }]; },
    claimTips: async handle => { calls.push(["claimTips", handle]); return { attempts: [{ escrow, amount: 4, claimed: 4, address }], payouts: [] }; },
  };
  const app = await signedInAs("max", { names });
  app.wallet.getHistory = async () => ({ transfers: [{ id: "1", direction: "INCOMING", amount: 1, status: "COMPLETED", counterparty: address, type: "TRANSFER" }], requested: [], contacts: [], introductions: [], publicationFailure: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arriving/);
    assert.doesNotMatch(app.host.textContent, /arrived/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The claim reads a fresh listing of its own: a tip arriving between the
// app's listing and the claim is claimed too, and counted.
test("real App: a tip listed only by the claim's own read is counted in its total", async () => {
  const calls = [];
  const first = "1".repeat(64);
  const second = "2".repeat(64);
  const names = {
    ...claimingNames(calls, { credited: false }),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return [{ escrow: first, amount: 4, state: "waiting" }]; },
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      return { attempts: [{ escrow: first, amount: 4, claimed: 4, address: "a".repeat(64) }, { escrow: second, amount: 5, claimed: 5, address: "b".repeat(64) }], payouts: [] };
    },
  };
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /2 tips, .*arriving/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Once every payout of a claim is credited the claim screen asks nothing
// more of the wallet: later balance updates read no whole history.
test("real App: a settled claim reads no whole history on later updates", async () => {
  const calls = [];
  const tips = Array.from({ length: 3 }, (_, i) => ({ escrow: String(i).padStart(64, "e"), address: String(i).padStart(64, "a") }));
  const names = {
    ...claimingNames(calls),
    waitingTips: async handle => { calls.push(["waitingTips", handle]); return tips.map(({ escrow }) => ({ escrow, amount: 1, state: "waiting" })); },
    claimTips: async handle => { calls.push(["claimTips", handle]); return { attempts: tips.map(({ escrow, address }) => ({ escrow, amount: 1, claimed: 1, address })), payouts: [] }; },
    collect: async handle => {
      calls.push(["collect", handle]);
      return calls.some(c => c[0] === "claimTips") ? tips.map(({ escrow, address }) => ({ escrow, handle, address, amount: 1, state: "credited", acknowledged: true })) : [];
    },
  };
  const app = await signedInAs("max", { names });
  const received = (counterparty, id) => ({ id: String(id), direction: "INCOMING", amount: 1, status: "COMPLETED", counterparty, type: "TRANSFER" });
  const history = tips.map(({ address }, i) => received(address, i));
  let whole = 0;
  app.wallet.getHistory = async (limit = 20) => {
    if (limit > 1000) whole += 1;
    return { transfers: history.slice(0, limit), requested: [], contacts: [], introductions: [], publicationFailure: null };
  };
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /3 tips, .*arrived/);
    const settled = whole;
    await app.emit({ type: "balance_update" });
    await app.emit({ type: "balance_update" });
    assert.equal(whole, settled, "no whole-history read once every payout is in");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim whose answer was lost is shown not claimed, but the service may
// have taken it: once a collection finds its payout credited in the wallet,
// the tip is confirmed, and the headline counts it, whatever the claim said.
test("real App: a tip whose claim answer was lost is confirmed once the wallet credits its payout", async () => {
  const calls = [];
  const escrow = "e".repeat(64);
  const names = {
    ...claimingNames(calls),
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      return { attempts: [{ escrow, amount: 35, claimed: null, error: "The tip service did not answer", namesCode: null, address: "a".repeat(64) }], payouts: [] };
    },
  };
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.ok(calls.some(c => c[0] === "claimTips"), "claimed");
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arrived/);
    assert.match(app.host.textContent, /Confirmed/);
    assert.doesNotMatch(app.host.textContent, /Not claimed/);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Another tab (or this wallet's collection elsewhere in the browser)
// credits a claim's payout and tells the service, which then lists it no
// more: this tab still sees the tip in, by asking the wallet, whose saved
// state the other tab's credit is in, about the payout's coin. Once every
// row is settled, nothing more is asked.
test("real App: a payout credited in another tab is confirmed here, and asking stops once settled", async () => {
  const calls = [];
  const escrow = "e".repeat(64);
  const coin = "c".repeat(64);
  const elsewhere = new Set();
  const names = {
    ...claimingNames(calls),
    claimTips: async handle => {
      calls.push(["claimTips", handle]);
      return { attempts: [{ escrow, amount: 35, claimed: 35, coin, address: "a".repeat(64) }], payouts: [] };
    },
    // The other tab acknowledged it: this one's collections find nothing.
    collect: async handle => { calls.push(["collect", handle]); return []; },
    received: async coins => { calls.push(["received", ...coins]); return coins.filter(c => elsewhere.has(c)); },
  };
  const app = await signedInAs("max", { names });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.emit({ type: "balance_update" }, 50);
    assert.match(app.host.textContent, /1 tip, .*arriving/);
    elsewhere.add(coin);
    await app.emit({ type: "wallet_changed" });
    assert.match(app.host.textContent, /1 tip, .*arrived/);
    const asked = calls.filter(c => c[0] === "received").length;
    await app.emit({ type: "wallet_changed" });
    await app.emit({ type: "balance_update" });
    assert.equal(calls.filter(c => c[0] === "received").length, asked, "nothing asked once settled");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Linking another handle saves the one it replaces as owed in the same
// transaction, before anything is claimed for it: when that save fails,
// nothing is saved or claimed and the claim says so; its retry, once
// storage allows, saves both and claims, and both handles are collected
// from then on, so neither's payouts are left behind.
test("real App: a handle linked in place of another is saved, with the other owed, before its claim", async () => {
  const calls = [];
  let later = 0;
  const app = await signedInAs("max", { names: claimingNames(calls), clock: () => Date.now() + later, seed({ metadata }) {
    metadata.setItem("glass_x_handle", entries("old"));
  } });
  const sync = async () => { later += 60 * 60 * 1000; await app.emit(); };
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.ok(calls.some(c => c[0] === "register"), "registered");
    assert.ok(!calls.some(c => c[0] === "claimTips"), "nothing claimed while the link cannot be saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("old"), "unchanged while the owed list cannot be saved");
    const before = calls.length;
    await sync();
    const collects = handles => calls.filter(c => c[0] === "collect").map(c => c[1]).slice(-handles);
    // Still linked, it is listed, and collected once the listing shows a
    // payout for it.
    assert.ok(calls.some((c, i) => i >= before && c[0] === "waitingTips" && c[1] === "old"), "the handle linked before is looked at meanwhile");
    app.recover();
    await app.click("Retry");
    await app.emit();
    assert.equal(calls.filter(c => c[0] === "register").length, 1, "the retry does not register again");
    assert.ok(calls.some(c => c[0] === "claimTips" && c[1] === "max"), "claimed once saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
    assert.equal(app.metadata.getItem("glass_x_owed"), entries("old"));
    await sync();
    assert.deepEqual(collects(2), ["max", "old"]);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// Where wallet `owner`'s metadata `key` is kept in the harness's storage.
const metadataKey = (owner, key) => "glass_wallet_metadata:v1:" + JSON.stringify([["app-test"], owner, key]);

// A claim is made only once its handle is saved with the wallet, linked or
// owed: a claim made while the handle lived only in this tab's memory would
// leave its payout uncollected after a reload. When the save fails nothing
// is claimed, the claim says so, and a browser reopened later still
// collects the handle linked before.
test("real App: a handle is saved before its claim, so a reload still collects what it claimed", async () => {
  const stored = new Map();
  const calls = [];
  const names = claimingNames(calls);
  const saved = (handle) => {
    const link = JSON.parse(stored.get(metadataKey("wallet-a", "glass_x_handle")) ?? "null");
    const owed = JSON.parse(stored.get(metadataKey("wallet-a", "glass_x_owed")) ?? "[]");
    return link === handle || owed.includes(handle);
  };
  const claimedUnsaved = [];
  const claimTips = names.claimTips;
  names.claimTips = async (handle) => { if (!saved(handle)) claimedUnsaved.push(handle); return claimTips(handle); };
  const first = await signedInAs("max", { names, stored, seed({ metadata }) {
    metadata.setItem("glass_x_handle", entries("old"));
  } });
  try {
    first.blockOwedWrites();
    await first.activate("wallet-a"); await first.emit();
    assert.deepEqual(claimedUnsaved, [], "nothing is claimed for a handle no record holds");
    assert.ok(!calls.some(c => c[0] === "claimTips"), "the claim waits for the save");
    assert.match(first.host.textContent, /could not save @max/i, "the claim says why");
  } finally { await first.close(); window.history.replaceState(null, "", "/"); }
  // The browser reopened: every handle a claim was made for is collected.
  const claimed = new Set(calls.filter(c => c[0] === "claimTips").map(c => c[1]));
  calls.length = 0;
  const reopened = await harness({ initiallyActive: "wallet-a", names, stored, clock: () => Date.now() + 60 * 60 * 1000 });
  try {
    await reopened.activate("wallet-a"); await reopened.emit();
    // Collected, or, for the handle linked, listed (and collected once the
    // listing shows a payout for it).
    const collected = new Set(calls.filter(c => c[0] === "collect" || c[0] === "waitingTips").map(c => c[1]));
    for (const handle of claimed) assert.ok(collected.has(handle), `@${handle} collected after the reload`);
    assert.ok(collected.has("old"), "the handle linked before is still collected");
  } finally { await reopened.close(); }
});

// A link change that could not be saved belongs to the wallet it was made
// in: another wallet installed in this tab afterwards keeps its own link,
// and its bundles go on being topped up.
test("real App: an unlink that could not be saved never reaches the next wallet", async () => {
  const stored = new Map();
  stored.set(metadataKey("wallet-b", "glass_x_handle"), entries("bob"));
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => { calls.push(["collect", handle]); return []; },
    // Another wallet holds @max now; @bob is wallet B's.
    topUp: async handle => {
      calls.push(["topUp", handle]);
      if (handle === "max") throw Object.assign(new Error("key"), { namesCode: "key" });
    },
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, stored, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_handle", entries("max"));
  } });
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls.at(-1), ["topUp", "max"]);
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"), "the unlink could not be saved");
    app.recover();
    await app.activate("wallet-b");
    later += 60 * 60 * 1000; await app.emit();
    later += 60 * 60 * 1000; await app.emit();
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("bob"), "wallet B's link is its own");
    assert.equal(app.metadata.getItem("glass_x_owed"), null);
    assert.deepEqual(calls.filter(c => c[0] === "topUp").at(-1), ["topUp", "bob"], "and its bundles are topped up");
  } finally { await app.close(); }
});

// Settling one owed handle removes only that handle from the list as saved
// when the write is made: a handle another tab saved as owed meanwhile, its
// payout still to come, stays collected.
test("real App: settling an owed handle keeps one another tab saved meanwhile", async () => {
  const stored = new Map();
  let otherTab = false;
  // Another tab takes the wallet's lock first and saves @new as owed.
  const transact = async (apply) => {
    if (otherTab) {
      otherTab = false;
      const key = metadataKey("wallet-a", "glass_x_owed");
      stored.set(key, JSON.stringify([...JSON.parse(stored.get(key) ?? "[]"), { handle: "new", id: ACCOUNT.new }]));
    }
    return apply();
  };
  const calls = [];
  const names = {
    refresh: async () => [], list: async () => ({ tips: [] }),
    status: async () => ({ max_bundles: 4 }),
    collect: async handle => {
      calls.push(["collect", handle]);
      if (handle !== "old") return [];
      // The service owes this wallet nothing more under @old.
      otherTab = true;
      throw Object.assign(new Error("key"), { namesCode: "key" });
    },
    topUp: async () => {},
  };
  let later = 0;
  const app = await harness({ initiallyActive: "wallet-a", names, stored, transact, clock: () => Date.now() + later, seed({ metadata }) {
    metadata.activate("wallet-a");
    metadata.setItem("glass_x_owed", entries("old"));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls, [["collect", "old"]]);
    assert.equal(app.metadata.getItem("glass_x_owed"), entries("new"), "only @old is settled");
    later += 60 * 60 * 1000; await app.emit();
    assert.deepEqual(calls.at(-1), ["collect", "new"], "@new is collected on");
  } finally { await app.close(); }
});

// A claim's Retry, offered in wallet A after A could not save @max, is not
// offered once wallet B (linked to @bea) is installed, and never saves @max
// as B's link with @bea moved to owed, which would stop @bea's bundles
// being topped up. The claim and all it offers belong to A: the switch
// closes it, and B's handles stay.
test("real App: a claim's Retry from wallet A is dismissed by a switch and never saves @max in wallet B", async () => {
  const stored = new Map();
  stored.set(metadataKey("wallet-b", "glass_x_handle"), entries("bea"));
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), stored, seed({ metadata }) {
    metadata.setItem("glass_x_handle", entries("old"));
  } });
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /could not save @max/);
    assert.ok(app.button("Retry"), "wallet A's claim offers Retry");
    app.recover();
    await app.activate("wallet-b"); await app.emit();
    assert.ok(!app.button("Retry"), "the switch closed wallet A's claim");
    assert.doesNotMatch(app.host.textContent, /@max/);
    await app.emit();
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_handle")), entries("bea"), "wallet B's link is its own");
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_owed")), undefined, "and @bea is not moved to owed");
    assert.deepEqual(calls.filter(c => c[1] === "max" || c[0] === "register"), [["register"]], "nothing more is asked for @max");
assert.deepEqual(calls.filter(c => c[0] === "topUp").at(-1), ["topUp", "bea"], "@bea's bundles are still topped up");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim still running when another wallet is installed goes no further:
// its next steps are refused (they are bound to wallet A), nothing is saved
// in wallet B, and B is shown nothing of it, least of all a storage error.
test("real App: a claim running when the wallet switches makes no further call and shows nothing on the new wallet", async () => {
  const stored = new Map();
  stored.set(metadataKey("wallet-b", "glass_x_handle"), entries("bea"));
  const calls = [];
  const names = claimingNames(calls);
  let registered;
  const registering = new Promise(resolve => { registered = resolve; });
  names.register = async () => { calls.push(["register"]); await registering; return { account: { handle: "max" } }; };
  const app = await signedInAs("max", { names, stored });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Linking @max/);
    await app.activate("wallet-b");
    await app.settle(() => registered());
    await app.emit();
    assert.doesNotMatch(app.host.textContent, /@max|could not save|storage/i, "wallet B is shown nothing of A's claim");
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_handle")), entries("bea"));
    assert.equal(stored.get(metadataKey("wallet-b", "glass_x_owed")), undefined);
    assert.deepEqual(calls.filter(c => c[1] === "max"), [], "nothing is topped up, listed or claimed for @max");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A sign-in this tab did not start (the faucet's opt-in, a link from
// elsewhere) is linked only on the user's word, which the claim asks with
// what linking tells the tip service; it is not asked at all for an account
// linked here already, nor past the cap; and an account bound to another
// wallet goes on to the question whether to link it here instead.
test("real App: a sign-in from elsewhere asks before linking, with what the tip service learns", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), mark: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Link @max to this wallet and claim its tips\?/);
    assert.match(app.host.textContent, /The tip service will know this wallet belongs to @max\./);
    assert.deepEqual(calls.filter(c => c[0] === "register"), [], "nothing registered before Yes");
    await app.click("Link to this wallet");
    await app.emit();
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]]);
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: a sign-in from elsewhere for a linked account, or past the cap, links nothing", async () => {
  for (const [linked, handle, words] of [[["max"], "max", /Tips to @max already arrive in this wallet\. Nothing was changed\./], [["max", "bob", "bea", "newer", "new"], "maxx", /already receives tips for 5 X handles, the most it can\. Nothing was linked\./]]) {
    const calls = [];
    const app = await signedInAs(handle, { names: claimingNames(calls), mark: null, seed({ metadata }) { metadata.setItem("glass_x_handle", entries(...linked)); } });
    try {
      await app.activate("wallet-a"); await app.emit();
      assert.match(app.host.textContent, words);
      assert.ok(!app.button("Link to this wallet"), "not asked");
      assert.deepEqual(calls.filter(c => c[0] === "register"), []);
      assert.equal(app.metadata.getItem("glass_x_handle"), entries(...linked));
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  }
});

test("real App: a sign-in from elsewhere for an account bound to another wallet asks whether to link it here", async () => {
  const calls = [];
  const names = claimingNames(calls);
  names.register = async (code, id, replace) => {
    calls.push(["register", id, replace]);
    if (!replace) throw Object.assign(new Error("bound"), { namesCode: "bound" });
    return { account: { handle: "max", user_id: id } };
  };
  const app = await signedInAs("max", { names, mark: null });
  try {
    await app.activate("wallet-a"); await app.emit();
    await app.click("Link to this wallet");
    await app.emit();
    assert.match(app.host.textContent, /@max is linked to another wallet\. Link it to this one instead\?/);
    await app.click("Link it here");
    await app.emit();
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register", "1", false], ["register", "1", true]], "the account's id each time");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The X sign-in leaves the page and comes back to it: a sign-in this tab
// began for one wallet is linked straight away only to that wallet (its
// view: identity and keyfile instance). Come back to another, or to another
// copy of the same seed installed in between, nothing is registered and the
// claim says to sign in again.
for (const [label, mark] of [
  ["another wallet", { view: makeView("wallet-b", "copy-1", null), names: NAMES_ORIGIN }],
  ["another copy of this wallet, installed since", { view: makeView("wallet-a", "copy-0", null), names: NAMES_ORIGIN }],
]) {
  test(`real App: an X sign-in begun for ${label} is not linked to the wallet open on its return`, async () => {
    const calls = [];
    window.history.replaceState(null, "", "/#names=signed_in&code=AbCdEfGh12345&handle=max&id=1");
    const app = await harness({ initiallyActive: "wallet-a", names: claimingNames(calls), seed(context) {
      context.metadata.activate("wallet-a");
      context.session.setItem("glass_names_sign_in", JSON.stringify(mark));
    } });
    try {
      await app.activate("wallet-a"); await app.emit();
      assert.deepEqual(calls.filter(c => c[0] === "register" || c[1] === "max"), [], "nothing registered or claimed");
      assert.match(app.host.textContent, /started from another wallet, so nothing was linked/);
      assert.ok(app.button("Try again"), "the claim offers a sign-in for this wallet");
      assert.equal(app.metadata.getItem("glass_x_handle"), null);
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  });
}

// A sign-in's one-time code goes only to the names service that issued it.
// One this tab began at another names service than the app is configured
// with now (the deployment's names URL changed while the user was at X),
// one a faucet opt-in's link says another issued, and one whose link names
// no service at all: none is sent anywhere, and the claim says to sign in
// again.
for (const [label, options, says] of [
  ["begun in this tab at another names service", { mark: { view: A_VIEW, names: "https://old-names.test" } }, /made with another tip service than this app uses now, so nothing was sent or linked\. Sign in again/],
  ["a faucet opt-in link from another names service", { mark: null, service: "https://old-names.test" }, /made with another tip service than this app uses now, so nothing was sent or linked\. Sign in again/],
  ["a link naming no names service", { mark: null, service: null }, /wasn't started from this wallet site in this browser, so nothing was sent or linked\. Sign in again/],
  ["begun in this tab by a build that recorded no names service", { mark: { view: A_VIEW, names: undefined } }, /wasn't started from this wallet site in this browser, so nothing was sent or linked\. Sign in again/],
  // A mark with no view (an earlier build's) names no wallet: not this tab's sign-in.
  ["begun in this tab by a build that marked no wallet view", { mark: { owner: "wallet-a", install: null, names: NAMES_ORIGIN } }, /wasn't started from this wallet site in this browser, so nothing was sent or linked\. Sign in again/],
]) {
  test(`real App: an X sign-in ${label} sends its code nowhere`, async () => {
    const calls = [];
    const names = claimingNames(calls);
    const app = await signedInAs("max", { names, ...options });
    try {
      await app.activate("wallet-a"); await app.emit();
      assert.deepEqual(calls.filter(c => c[0] === "register" || c[1] === "max"), [], "nothing registered or claimed");
      assert.ok(!app.button("Link to this wallet"), "not offered");
      assert.match(app.host.textContent, says);
      assert.ok(app.button("Try again"), "the claim offers a sign-in at this service");
      assert.equal(app.metadata.getItem("glass_x_handle"), null);
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  });
}

// A phone often brings the X sign-in back in a new tab (X's app opens the
// return there), with none of the tab's mark: the browser-wide record of a
// sign-in begun at this site in the last 30 minutes names the names service
// to send the code to, and the return is asked before it is linked, as a
// link from elsewhere is. The record is used once by a return, left by a
// load that is not one, and read as none once expired; a link's `service`
// wins over it, and a record naming another names service sends nothing.
const BEGUN_KEY = "glass_names_sign_in_begun";
const begunRecord = (names, ago) => JSON.stringify({ names, at: Date.now() - ago });
test("real App: an X sign-in back in a new tab asks, then links through the names service this browser began it at", async () => {
  const calls = [];
  let stored;
  const app = await signedInAs("max", { names: claimingNames(calls), mark: null, service: null, seed(context) {
    stored = context.stored;
    stored.set(BEGUN_KEY, begunRecord(NAMES_ORIGIN, 60 * 1000));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(stored.has(BEGUN_KEY), false, "used up by the return");
    assert.match(app.host.textContent, /Link @max to this wallet and claim its tips\?/);
    assert.deepEqual(calls.filter(c => c[0] === "register"), [], "nothing registered before Yes");
    await app.click("Link to this wallet");
    await app.emit();
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]]);
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: an X sign-in back in the tab that began it is linked at once and clears the browser-wide record", async () => {
  const calls = [];
  let stored;
  const app = await signedInAs("max", { names: claimingNames(calls), seed(context) {
    stored = context.stored;
    stored.set(BEGUN_KEY, begunRecord(NAMES_ORIGIN, 60 * 1000));
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(stored.has(BEGUN_KEY), false, "used up by the return");
    assert.ok(!app.button("Link to this wallet"), "not asked");
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]]);
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

for (const [label, record, service, says] of [
  ["begun more than 30 minutes ago", begunRecord(NAMES_ORIGIN, 31 * 60 * 1000), null, /wasn't started from this wallet site in this browser, so nothing was sent or linked\. Sign in again/],
  ["begun at another names service", begunRecord("https://old-names.test", 60 * 1000), null, /made with another tip service than this app uses now, so nothing was sent or linked\. Sign in again/],
  ["whose link names another names service than this browser began one at", begunRecord(NAMES_ORIGIN, 60 * 1000), "https://old-names.test", /made with another tip service than this app uses now, so nothing was sent or linked\. Sign in again/],
]) {
  test(`real App: an X sign-in back in a new tab ${label} sends its code nowhere`, async () => {
    const calls = [];
    let stored;
    const app = await signedInAs("max", { names: claimingNames(calls), mark: null, service, seed(context) {
      stored = context.stored;
      stored.set(BEGUN_KEY, record);
    } });
    try {
      await app.activate("wallet-a"); await app.emit();
      assert.deepEqual(calls.filter(c => c[0] === "register" || c[1] === "max"), [], "nothing registered or claimed");
      assert.ok(!app.button("Link to this wallet"), "not offered");
      assert.match(app.host.textContent, says);
      assert.equal(stored.has(BEGUN_KEY), false, "removed");
    } finally { await app.close(); window.history.replaceState(null, "", "/"); }
  });
}

// Sign in with X marks the tab with the wallet, and the browser with only
// the names service and the time.
test("real App: Sign in with X records the names service it begins at, browser-wide", async () => {
  const calls = [];
  window.history.replaceState(null, "", "/#names=expired");
  const names = { ...claimingNames(calls), loginUrl: async () => { calls.push(["loginUrl"]); return "https://names.test/login"; } };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a"); await app.emit();
    const before = Date.now();
    await app.click("Try again");
    await app.emit();
    assert.deepEqual(calls.filter(([call]) => call === "loginUrl"), [["loginUrl"]]);
    const record = JSON.parse(app.stored.get(BEGUN_KEY));
    assert.deepEqual(Object.keys(record).sort(), ["at", "names"], "nothing but the service and the time");
    assert.equal(record.names, NAMES_ORIGIN);
    assert.ok(record.at >= before && record.at <= Date.now());
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: the wallet opened in another tab while X signs in leaves the record for the return", async () => {
  let stored;
  const record = begunRecord(NAMES_ORIGIN, 60 * 1000);
  const app = await harness({ initiallyActive: "wallet-a", names: claimingNames([]), seed(context) {
    context.metadata.activate("wallet-a");
    stored = context.stored;
    stored.set(BEGUN_KEY, record);
  } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(stored.get(BEGUN_KEY), record, "kept");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The registration succeeds while the wallet registry cannot be saved, so
// the handle cannot be saved and nothing is claimed; once storage recovers,
// the registry's generation goes from unknown to 1, but the same wallet has
// stayed open throughout and its session is unchanged: Retry saves the
// handle and claims, without registering again.
test("real App: a claim's Retry saves the handle and claims once storage recovers in the same wallet", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), blockRegistryWrites: true, mark: { view: A_VIEW } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.equal(app.metadata.generation, null, "the registry could not be saved");
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]], "the sign-in's return registered");
    assert.ok(!calls.some(c => c[0] === "claimTips"), "nothing claimed while the handle cannot be saved");
    assert.match(app.host.textContent, /could not save @max/);
    app.recover();
    await app.emit();
    assert.equal(app.metadata.generation, 1, "the registry recorded the wallet once it could");
    await app.click("Retry");
    await app.emit();
    assert.equal(calls.filter(c => c[0] === "register").length, 1, "the retry does not register again");
    assert.ok(calls.some(c => c[0] === "claimTips" && c[1] === "max"), "claimed once saved");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A claim's Retry offered in wallet A is closed by a switch to B and back
// to A even when the registry recorded neither switch.
test("real App: a claim's Retry is dismissed by a switch away and back while the registry cannot be saved", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), seed({ metadata }) {
    metadata.setItem("glass_x_handle", entries("old"));
  } });
  try {
    app.blockOwedWrites();
    await app.activate("wallet-a"); await app.emit();
    assert.ok(app.button("Retry"), "wallet A's claim offers Retry");
    app.blockRegistryWrites();
    const generation = app.metadata.generation;
    await app.activate("wallet-b");
    await app.activate("wallet-a"); await app.emit();
    assert.equal(app.metadata.generation, generation, "neither switch was recorded");
    assert.ok(!app.button("Retry"), "the switch closed the claim begun before it");
    assert.doesNotMatch(app.host.textContent, /@max/);
    assert.deepEqual(calls.filter(c => c[1] === "max" || c[0] === "register"), [["register"]], "nothing more is asked for @max");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// A sign-in begun while the registry could not be saved carries no record;
// come back to that wallet, recorded first since, it is linked at once.
test("real App: an X sign-in begun while the registry could not be saved is linked to that wallet on its return", async () => {
  const calls = [];
  const app = await signedInAs("max", { names: claimingNames(calls), mark: { view: A_VIEW } });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.deepEqual(calls.filter(c => c[0] === "register"), [["register"]]);
    assert.ok(calls.some(c => c[0] === "claimTips" && c[1] === "max"), "claimed");
    assert.equal(app.metadata.getItem("glass_x_handle"), entries("max"));
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

// The escrowed tips' states Activity marks its rows with are the wallet's
// own: a row of the wallet installed next, even with the same payment id,
// is never shown as the wallet before's tip, with its Take back.
test("real App: Activity drops the tip states of the wallet before a switch", async () => {
  const { activityHistory } = await import("../client/src/activity.js");
  let app;
  const names = {
    refresh: async () => [], status: async () => ({ max_bundles: 4 }), collect: async () => [], topUp: async () => {},
    // Wallet B's listing has not come back yet.
    list: () => app.metadata.identity === "wallet-a"
      ? Promise.resolve({ tips: [{ payment: "0", handle: "max", status: "waiting", escrow: "e".repeat(64), expires_at: 1_800_000_000 }] })
      : new Promise(() => {}),
  };
  app = await harness({ initiallyActive: "wallet-a", names });
  app.wallet.getHistory = async () => activityHistory({ history: [{
    id: 0, direction: "sent", amount: 5, counterparty: "a".repeat(64), coin: "c".repeat(64), nullifier: null,
    status: "confirmed", confirmation: "confirmed", courier: "https://courier.test", timestamp: 1_790_000_000,
  }], receipt: false, incoming: [], requests: [] });
  try {
    await app.activate("wallet-a"); await app.emit();
    assert.match(app.host.textContent, /Waiting for @max to claim/);
    // Take back is in the row's action bar, as every row's actions are.
    await app.expand("@max");
    assert.ok(app.button("Take back the tip to @max"), "wallet A's tip can be taken back");
    await app.activate("wallet-b"); await app.emit();
    assert.doesNotMatch(app.host.textContent, /@max/, "wallet B's payment is not A's tip");
    assert.ok(!app.button("Take back the tip to @max"), "nor offers its Take back");
  } finally { await app.close(); }
});

// The slide submits this review once, using the wallet's current limits.
test("real App: a tip list checks the wallet's balance at handoff and sends once from the slide", async () => {
  let saved = null, saves = 0, sends = 0, balance = 100;
  const names = {
    batchAvailable: true,
    resolve: async (handle) => ({ handle, registered: true, address: "a".repeat(64) }),
    batchLimits: async () => ({ balance, escrows: 3 }),
    loadTipBatch: async () => ({ draft: saved, ids: sends ? [10] : [], delivery: [{ payment: { proof_delivered: true } }] }),
    saveTipBatch: async (draft) => { saves++; saved = draft; },
    clearTipBatch: async () => { saved = null; },
    sendTipBatch: async () => { sends++; return [10]; },
    refresh: async () => [], list: async () => ({ tips: [] }),
  };
  const app = await harness({ initiallyActive: "wallet-a", names });
  try {
    await app.activate("wallet-a");
    await app.click("Send");
    await app.click("Send to multiple recipients");
    await app.fill("Contact or X @handle", "@alice");
    await app.click("Choose @alice");
    await app.click("Continue with 1");
    await app.amountFor(0, "1");
    balance = 0;
    await app.click("Slide to send");
    assert.match(app.host.textContent, /Your balance is too low for this send\./);
    assert.equal(saved, null);
    assert.equal(saves, 0);
    assert.equal(sends, 0);
    assert.ok(app.button("Slide to send"), "the review stays open after the refusal");
    balance = 100;
    await app.click("Slide to send");
    assert.equal(saves, 1, "the slide saves the reviewed list once");
    assert.equal(sends, 1, "the slide submits the list immediately");
    assert.equal(saved, null, "cleared once the wallet made the tips");
  } finally { await app.close(); }
});

// Report an issue (report.jsx), where network.json names the server's
// `report`: a Settings row, the login screen's link and the `/#report` link.
const reportScreen = app => app.host.querySelector('[aria-label="Report an issue full screen"]');

test("real App: Settings offers Report an issue above Appearance, a page with a × back, only where reports are taken", async () => {
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false, report: true });
  try {
    await app.activate("wallet-a");
    await app.click("Settings");
    const row = app.button("Report an issue");
    assert.ok(row, "the row");
    assert.match(row.textContent, /Tell us what went wrong\. No account needed\./);
    const appearance = app.host.querySelector('button[aria-label^="Appearance"]');
    assert.ok(row.compareDocumentPosition(appearance) & window.Node.DOCUMENT_POSITION_FOLLOWING, "above Appearance");
    await app.click("Report an issue");
    assert.equal(app.host.querySelector('[aria-label="Report page"]')?.dataset.screen, "settings");
    assert.equal(app.button("Report an issue"), undefined, "in place of the list");
    await app.click("Close report an issue");
    assert.equal(app.host.querySelector('[aria-label="Report page"]'), null);
    assert.ok(app.button("Report an issue"), "back on Settings");
    await app.click("Report an issue");
    await app.click("Done");
    assert.ok(app.button("Report an issue"), "Done goes back to Settings too");
  } finally { await app.close(); }
  const off = await harness({ initiallyActive: "wallet-a", openActivity: false });
  try {
    await off.activate("wallet-a");
    await off.click("Settings");
    assert.ok(off.host.querySelector('button[aria-label^="Appearance"]'));
    assert.equal(off.button("Report an issue"), undefined, "no row without `report`");
  } finally { await off.close(); }
  const refused = await harness({ initiallyActive: "wallet-a", openActivity: false, report: "off" });
  try {
    await refused.activate("wallet-a");
    await refused.click("Settings");
    assert.ok(refused.host.querySelector('button[aria-label^="Appearance"]'));
    assert.equal(refused.button("Report an issue"), undefined, "no row while the server takes no reports");
  } finally { await refused.close(); }
});

test("real App: the login screen's Report an issue opens the page full screen, and × goes back", async () => {
  const app = await harness({ newWallet: true, report: true });
  try {
    await app.click("Report an issue");
    assert.equal(reportScreen(app)?.dataset.screen, "login");
    assert.ok(app.button("Create new wallet"), "over the login screen");
    await app.click("Close report an issue");
    assert.equal(reportScreen(app), null);
  } finally { await app.close(); }
  const off = await harness({ newWallet: true });
  try {
    assert.equal(off.button("Report an issue"), undefined, "no link without `report`");
  } finally { await off.close(); }
  const refused = await harness({ newWallet: true, report: "off" });
  try {
    assert.ok(refused.button("Create new wallet"));
    assert.equal(refused.button("Report an issue"), undefined, "no link while the server takes no reports");
  } finally { await refused.close(); }
});

test("real App: /#report opens the page even while the server takes no reports (the page says so)", async () => {
  window.history.replaceState(null, "", "/#report");
  const app = await harness({ newWallet: true, report: "off" });
  try {
    assert.equal(reportScreen(app)?.dataset.screen, "login");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: /#report opens the page over the login screen, and is taken out of the address bar", async () => {
  window.history.replaceState(null, "", "/#report");
  const app = await harness({ newWallet: true, report: true });
  try {
    assert.equal(window.location.hash, "", "read and cleared as the page loads");
    assert.equal(reportScreen(app)?.dataset.screen, "login");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: /#report opens the page over the open wallet, at load and as the link changes", async () => {
  window.history.replaceState(null, "", "/#report");
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false, report: true });
  try {
    assert.equal(window.location.hash, "");
    await app.activate("wallet-a");
    assert.equal(reportScreen(app)?.dataset.screen, "home", "the tab open under it");
    await app.click("Close report an issue");
    assert.equal(reportScreen(app), null);
    await app.click("Contacts");
    await act(async () => {
      window.location.hash = "report";
      await new Promise(resolve => setTimeout(resolve, 20));
      await tick();
    });
    assert.equal(reportScreen(app)?.dataset.screen, "contacts", "a link opened on the loaded page");
    assert.equal(window.location.hash, "", "and cleared");
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});

test("real App: without `report`, /#report opens nothing", async () => {
  window.history.replaceState(null, "", "/#report");
  const app = await harness({ initiallyActive: "wallet-a", openActivity: false });
  try {
    await app.activate("wallet-a");
    assert.equal(reportScreen(app), null);
  } finally { await app.close(); window.history.replaceState(null, "", "/"); }
});
