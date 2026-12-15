/**
 * The engine behind `ShieldedWallet` (`./index.ts`): loading the wallet
 * module, and the queue, lock, background sync, contacts, couriers, gifts
 * and single steps over it. Not the package's public face.
 *
 * The wallet itself is a WebAssembly module served from
 * {@link DEFAULT_SOURCE}. Every call into it is queued (the module refuses
 * overlapping calls), and amounts are plain numbers of sats.
 */

/** Where the wallet module and the network description are served. */
export const DEFAULT_SOURCE = "https://wallet.shieldedcsv.com/sdk/";

/**
 * The Web Lock one open wallet holds, so two tabs never save over each other:
 * one per wallet name. The unnamed wallet of a page's `localStorage` is under
 * the key the wallet app keeps its wallet under, so it takes the app's lock
 * (`glass-wallet`, which the app takes for each of its calls) and holds it
 * while open: an app tab of the origin then waits for it.
 */
const lockName = (name: string | undefined, local: boolean) =>
  name !== undefined ? `shielded-csv-wallet-sdk:${name}` : local ? "glass-wallet" : "shielded-csv-wallet-sdk";

/**
 * The Web Lock over the whole storage, held only while a call that stores,
 * opens or clears a wallet runs ({@link storeLocked}). Its name holds a
 * character a wallet name cannot, so no wallet's lock is called the same.
 */
const STORE_LOCK = "shielded-csv-wallet-sdk:storage!";

// What the wallet app writes in `localStorage` beside its wallet, and the
// SDK never does: the count of its saves, and the mark of the wallet it makes
// ahead of time.
const APP_KEYS = ["glass_keyfile_seq", "glass_wallet_unused"];

/**
 * Refuse the unnamed wallet of this page's `localStorage` where it is the
 * wallet app's. The app keeps more of that wallet than the keyfile the SDK
 * sees (a copy shared between its tabs, in IndexedDB, that can be newer,
 * and a wallet it made ahead and may discard), and it would take its own
 * over what the SDK saved: payments the SDK signed could be lost. So the
 * SDK does not open it on the app's own origin (the one `walletUrl` names),
 * nor on an origin where the app has kept a wallet.
 */
function refuseAppWallet(walletUrl: string): void {
  let kept = false;
  try {
    const storage = globalThis.localStorage;
    kept = Boolean(storage) && APP_KEYS.some((key) => storage.getItem(key) !== null);
  } catch {}
  const here = globalThis.location?.origin;
  if (kept || (here !== undefined && here === new URL(walletUrl).origin)) {
    throw new Error(
      "the unnamed wallet of this origin's localStorage is the wallet app's, which keeps more of it than the SDK sees: " +
        "open a wallet by options.name, or keep it in a storage of your own (options.storage)",
    );
  }
}

/** The description of a network, as the source's manifest gives it. */
export interface NetworkConfig {
  publisher: string;
  vrpc?: string;
  archive?: string;
  /** The courier payment requests name and `receive` pulls from. */
  courier?: string;
  /** The courier the encrypted backup is kept at. Defaults to `courier`. */
  backup?: string;
  /** Which prefix payment requests carry: `scsv1`, `tscsv1` or `rscsv1`. */
  chain: "main" | "test" | "local";
  validator?: string;
  validator_url?: string;
  publisher_key?: string;
  uniqueness_window: number;
  max_anchor_age: number;
  sequencing?: "l1" | "validator";
  marker?: string;
  nonce?: string;
  explorer?: string;
  withdraw?: string;
  names?: string;
  [key: string]: unknown;
}

/**
 * Where a wallet's keyfile is kept: the three calls of the Web Storage API.
 * `setItem` returns once the value is stored for good and throws if it
 * cannot be: the wallet saves a signed state there before submitting it.
 */
export interface WalletStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export interface ConnectOptions {
  /**
   * Base URL serving `manifest.json` and the wallet module it names.
   * Defaults to {@link DEFAULT_SOURCE}. The module runs with the wallet's
   * keys: keep this a constant, never a value from the URL or from a user.
   */
  source?: string;
  /** The network to use instead of the one the source's manifest describes. */
  network?: NetworkConfig;
  /** An already loaded wallet module, instead of importing it from `source`. */
  module?: unknown;
  /**
   * Run this build of the wallet module and no other: the 64 hex digits of
   * its hash ({@link moduleHash}). The build is fetched from its directory
   * under `source` ({@link pinnedFiles}) and checked against the hash before
   * any of it runs, so the host cannot hand this page other code. Without it
   * the build the source's manifest names is run as served.
   */
  moduleHash?: string;
  /** The wallet app {@link Sdk.payLink} links to. Defaults to the site `source` belongs to. */
  walletUrl?: string;
  /**
   * Keep the wallet here instead of in the page's `localStorage`, for a host
   * that has none or wants the wallet elsewhere. One storage per page or
   * process: a later `connect` must name the same. The page's
   * `localStorage` passed here, or `null`, is the default store, as if
   * none were.
   */
  storage?: WalletStorage | null;
  /**
   * Which wallet of the storage: a name of your choosing, 1 to 64 of the
   * characters `A-Z`, `a-z`, `0-9`, `_` and `-`. Each name is a wallet of
   * its own, with its own 12 words, and any number of them can be open at
   * once. Without a name it is the storage's unnamed wallet. A storage keeps
   * a wallet once: restoring or importing one it holds under another name
   * is refused.
   */
  name?: string;
}

/** One payment sent or coin received. */
export interface Transfer {
  /** The wallet's own number for this transfer. */
  id: number;
  direction: "sent" | "received";
  /** In sats. */
  amount: number;
  /**
   * The address paid (sent) or paid at (received), hex. Every request has an
   * address of its own ({@link ParsedRequest.address}), so for a received
   * coin this says which request it settled.
   */
  counterparty: string;
  /** The coin's identifier, hex. */
  coin: string;
  /**
   * `pending`: made, not yet published. `published`: with the publisher.
   * `l2_confirmed` / `confirmed`: in the ledger. `delivered`: its proof
   * reached the recipient's courier. `delivery_failed`: the courier refused
   * it; `sync` tries again.
   */
  status: "pending" | "published" | "l2_confirmed" | "confirmed" | "delivered" | "delivery_failed";
  confirmation: "pending" | "published" | "l2_confirmed" | "confirmed";
  proof_delivered: boolean;
  handoff_delivered: boolean;
  /** Unix seconds, when known. */
  timestamp: number | null;
  /** The Bitcoin transaction carrying it, once located. */
  txid: string | null;
  /** For a sent payment, the courier its proof goes to; null when it is handed over by hand. */
  courier: string | null;
  /** For a sent payment, the id of the contact it went to, or null. */
  payee: number | null;
  /**
   * For a received coin, the card its payer attached, or null: pass it to
   * {@link Contacts.add} to add the payer as a contact.
   */
  payer_card: string | null;
  [key: string]: unknown;
}

/** A coin handed to this wallet whose block has not landed yet: not in the balance. */
export interface IncomingCoin {
  coin: string;
  address: string;
  amount: number;
  timestamp: number | null;
}

/** A payment request as its text reads. */
export interface ParsedRequest {
  address: string;
  mailbox: string;
  courier: string | null;
  amount: number | null;
  memo: string | null;
  card: boolean;
}

/** How one of this wallet's own requests stands. Amounts are decimal strings. */
export interface RequestStatus {
  received: string;
  pending: string;
  payments: { id: number; amount: string }[];
  status: "open" | "partly_paid" | "paid";
}

export interface Recipient {
  /** The recipient's payment request (`scsv1…`, `tscsv1…`, `rscsv1…`), or a pay link ({@link Sdk.payLink}) carrying one. */
  to: string;
  /** In sats. Required unless the request names an amount; must equal it if it does. */
  amount?: number | bigint;
  /**
   * Your name for this payment, at most 128 bytes. A second `pay` with an
   * intent already paid is refused, so pass the same one when retrying.
   * Defaults to a random id, which makes a retry a new payment.
   */
  intent?: string;
  /**
   * Tell this contact who paid: the id {@link Contacts.attribution} names for
   * the request. Without it the payment is anonymous. A payment that can no
   * longer tell them is refused whole (`disclosureChanged`).
   */
  tell?: number;
  /**
   * Send this wallet's card along, so a payee that is no contact can add it
   * as one; only where {@link Contacts.canAttachCard} says so. Defaults to
   * the wallet's setting ({@link Contacts.setShareCard}).
   */
  attachCard?: boolean;
  /** Refuse (`requestAlreadySettled`) if this wallet already paid or dismissed the request. */
  requireUnpaid?: boolean;
  /**
   * Where the request was listed as open, which must still hold it: a
   * contact's request ({@link Contacts.incomingRequests}) or one an
   * introduction carried.
   */
  listed?:
    | { received: { contact: number; hash: string } }
    /** `card` is the introduction's `mailbox`, not its card text. */
    | { introduced: { card: string; hash: string } };
}

export interface PayOptions {
  /**
   * How long to wait for the payment's block, in milliseconds, at most
   * 4294967295 (about 49 days), the module's limit. 0 (the default)
   * returns once the payment is published; the background sync confirms
   * and delivers it and `payment_confirmed` fires.
   */
  waitMs?: number;
}

export interface Delivery {
  id: number;
  /** `courier`: posted to the recipient's courier. `download`: `proof` is to be handed over. */
  delivered: "courier" | "download" | null;
  proof: string | null;
  error: string | null;
}

export interface Payment {
  /** The transfer ids, one per recipient, in order. */
  ids: number[];
  nullifier: string;
  /** The balance after the payment, in sats. */
  balance: number;
  /** Whether the payment's block landed within `waitMs`. */
  landed: boolean;
  deliveries: Delivery[];
  /** The transfers made, as the history has them, in the order of `ids`. */
  transfers: Transfer[];
}

/**
 * What a failed `pay` throws. `paymentOutcome` says what happened to the
 * money: `not-made` may be tried again; `made` and `unknown` must not be
 * paid again under a new intent.
 */
export interface PaymentError extends Error {
  paymentOutcome: "made" | "not-made" | "unknown";
  /** The transfers a failed payment left in the wallet; `sync` finishes them. */
  paymentIds?: number[];
  /** Intents of this call that were paid earlier, and by which transfers. */
  paidIntents?: string[];
  paymentIdsPaid?: number[];
  /** `tell` or `attachCard` could not be carried out for the recipient at `disclosureIndex`. */
  disclosureChanged?: boolean;
  disclosureIndex?: number;
  /** A request that had to be open (`requireUnpaid`, `listed`) was paid, dismissed or cancelled. */
  requestAlreadySettled?: boolean;
  /**
   * An earlier payment was cut short after it was signed (the page or
   * process ended), and this call was refused, once, to say so: nothing was
   * made now, but the earlier payments `interruptedIds` stand and the sync
   * finishes them. Look at them before paying again: under a new `intent`
   * this would be a second payment.
   */
  paymentInterrupted?: boolean;
  interruptedIds?: number[];
  /** Set with `paymentInterrupted`, and when the outcome is uncertain: show the user the history first. */
  reviewPayment?: boolean;
}

export interface Received {
  amount: number;
  /** The balance after this coin. */
  balance: number;
  transfer: Transfer;
  /** The contact who said they paid it, by id, or null; see the `coin_received` event. */
  from: number | null;
  [key: string]: unknown;
}

export interface ReceiveResult {
  received: Received[];
  /** Proofs refused as invalid or not for this wallet. */
  rejected: number;
  /** Proofs left at the courier for a later pull. */
  deferred: number;
  /** Couriers that could not be reached. */
  unreachable: string[];
  [key: string]: unknown;
}

export interface CreatedWallet {
  wallet: Wallet;
  /** The 12 backup words. Show them once; with them `restoreWallet` brings the wallet back. */
  mnemonic: string;
  /** The wallet's first address, hex. */
  address: string;
}

export interface PublisherStatus {
  consensus_version: number;
  pending: number;
  uniqueness_window: number;
  max_anchor_age: number;
  [key: string]: unknown;
}

/** A coin made by {@link Steps.createCoin}: in the wallet, not yet published. */
export interface CreatedCoin {
  /** The coin's code. On its own it credits nobody. */
  code: string;
  nullifier: string;
  /** The balance after the coin, in sats. */
  balance: number;
}

export interface Published {
  /** The public nullifier of the transaction now pending. */
  nullifier: string;
  balance: number;
  /** The transaction pending from an earlier attempt was sent again. */
  resubmitted: boolean;
  /** The ledger already holds it. */
  already_published: boolean;
  /** A transaction that could no longer land was replaced by a new one. */
  resigned: boolean;
  [key: string]: unknown;
}

/**
 * What {@link Steps.ratchet} found. `landed`: the block is in and the
 * account moved on, `ratcheted.confirmed` being the payments confirmed.
 * Otherwise the transaction can still land in `blocks_until_stale` more
 * blocks, or (`replaced`) it could not any more and a new one was signed and
 * submitted in its place.
 */
export interface RatchetResult {
  landed: boolean;
  ratcheted: {
    nullifier: string;
    publication: { via: string; height: number; tip_height: number | null; description: string };
    anchored_at: string;
    confirmed: Transfer[];
  } | null;
  blocks_until_stale: number | null;
  replaced: boolean;
}

export interface LedgerState {
  advanced: boolean;
  /** The ledger root now trusted, hex, when it advanced. */
  root: string | null;
  via: string | null;
}

/**
 * The payment flow one step at a time, for callers who drive it themselves
 * instead of using {@link Wallet.pay} and {@link Wallet.start}. The order is
 * `createCoin` (any number) → `publish` → `ratchet` until it lands →
 * `deliver` each payment; the payee calls {@link Wallet.receive}.
 *
 * The module refuses a step out of order, so a mistake stalls a payment
 * rather than losing money: while a published transaction awaits its block
 * ({@link ratchetPending}) no new coin can be made, and nothing confirms or
 * is delivered until you call `ratchet` and `deliver`. Do not run
 * {@link Wallet.start} alongside unless you want it to take those steps too.
 */
export interface Steps {
  /** Make a coin paying `amount` sats to a request, offline. Not spendable by the payee until published. */
  createCoin(recipient: { to: string; amount: number }): Promise<CreatedCoin>;
  /**
   * Sign one transaction over every coin made since the last ratchet and
   * submit it, or send the pending one again. Safe to repeat: a state is
   * signed once. With no coin made it still publishes the account's state,
   * and the account then waits for that block like any other.
   */
  publish(): Promise<Published>;
  /**
   * Take up the pending transaction's block if it has landed. With
   * `observeOnly`, a transaction that can no longer land is left as it is
   * instead of being replaced.
   */
  ratchet(options?: { observeOnly?: boolean }): Promise<RatchetResult>;
  /** Whether a published transaction awaits its block. */
  ratchetPending(): Promise<boolean>;
  /** Whether the publisher's receipt for the pending transaction is held. */
  holdsReceipt(): Promise<boolean>;
  /** The pending transaction's public nullifier, or null. */
  pendingNullifier(): Promise<string | null>;
  /**
   * Hand a payment's coin over: to `courier` (default: the one its request
   * named), or with `"download"` get it back as text. Before the block lands
   * it goes pending; after `ratchet`, as its proof.
   */
  deliver(id: number, destination?: { courier: string } | "download"): Promise<Delivery>;
  /** Hand every payment of the pending transaction to its courier, pending the block. Best effort. */
  deliverPending(): Promise<void>;
  /** Complete received coins whose block has landed and look up transaction links. Refused while a ratchet is pending. */
  refreshPublications(): Promise<void>;
  /** Move the trusted ledger root up to the validator-attested tip. */
  updateLedgerState(): Promise<LedgerState>;
  /** Upload the encrypted backup if it changed. */
  backUp(): Promise<void>;
}

/** Someone this wallet exchanges cards with, so payments and requests between the two can be named. */
export interface Contact {
  id: number;
  name: string;
  /** Their current card: the `to` to pay them with. */
  card: string;
  /** They have not accepted yet. They can be paid, and a request to them goes as an introduction. */
  pending: boolean;
  /** The courier this wallet's cards for them name, if not the wallet's own. */
  courier: string | null;
  /** The courier their card names; null: they take payments by hand only and no messages. */
  card_courier: string | null;
  /** Unix seconds of the last update from them and to them. */
  applied_at: number;
  sent_at: number;
  /** The requests sent to them. */
  requests: { request: string; hash: string; amount: number | null; memo: string | null }[];
}

/** A contact, as {@link Contacts.payee} and {@link Contacts.attribution} name one. */
export interface ContactRef {
  contact: number;
  name: string;
}

/** Someone introduced themselves to this wallet's public card and waits for a decision. */
export interface Introduction {
  /** Their card. */
  card: string;
  /** Names the introduction to {@link Contacts.acceptIntroduction} and {@link Contacts.dismissIntroduction}. */
  mailbox: string;
  timestamp: number;
  /** What they asked to be paid; these become the contact's requests on acceptance. */
  requests: {
    request: string;
    hash: string;
    mailbox: string;
    amount: number | null;
    memo: string | null;
    timestamp: number;
    paid: boolean;
    settled: boolean;
  }[];
}

/** An open request a contact sent this wallet. */
export interface IncomingRequest {
  /** Unique per request and contact. */
  id: string;
  /** The request to {@link Wallet.pay}. */
  request: string;
  /** Names it to {@link Contacts.dismissRequest}. */
  hash: string;
  /** The contact's id and name. */
  from: number;
  from_name: string | null;
  address: string;
  amount: number | null;
  memo: string | null;
  timestamp: number;
  paid: boolean;
  /** Another contact sent a request to the same mailbox: whose it is cannot be told. */
  contested: boolean;
}

/** A request this wallet sent a contact, and how it stands. */
export interface SentRequest {
  contact: number;
  contact_name: string | null;
  request: string;
  hash: string;
  address: string;
  amount: number | null;
  memo: string | null;
  created: number;
  state: "open" | "paid" | "declined" | "cancelled";
  changed_at: number;
}

/** A request a contact sent this wallet, kept after it is settled. */
export interface ReceivedRequest {
  id: string;
  contact: number;
  /** Null once the contact was removed. */
  contact_name: string | null;
  hash: string;
  mailbox: string;
  amount: number | null;
  memo: string | null;
  received: number;
  state: "open" | "paid" | "dismissed" | "cancelled";
  changed_at: number;
  contested: boolean;
}

/**
 * Contacts and what they send each other through the courier. Everything
 * arrives with {@link Wallet.receive} (which {@link Wallet.start} runs): a
 * `mail_arrived` event says when these lists changed.
 *
 * Two wallets become contacts like this: A hands out {@link publicCard}; B
 * calls {@link add} with it and may {@link request} a payment, which reaches
 * A as an introduction; A calls {@link acceptIntroduction}. From then on
 * each can ask the other to pay, and a payment can say who paid
 * ({@link Recipient.tell}).
 */
export interface Contacts {
  /**
   * This wallet's public card: hand it to people who should be able to
   * introduce themselves. The text differs from call to call; the address in
   * it stays until {@link rotatePublicCard}.
   */
  publicCard(): Promise<string>;
  /** Move the public card to a fresh address, for instance after spam. Cards shared before go stale. */
  rotatePublicCard(): Promise<string>;
  list(): Promise<Contact[]>;
  /** Add the owner of a public card as a contact. Sends nothing; they can be paid at once. Returns the id. */
  add(name: string, card: string): Promise<number>;
  rename(id: number, name: string): Promise<void>;
  /** Remove a contact, cancelling the open requests sent to them first. */
  remove(id: number): Promise<void>;
  /** Give a contact a fresh card, for instance after a key leak. */
  newCard(id: number): Promise<void>;

  introductions(): Promise<Introduction[]>;
  /** Accept an introduction as contact `name`; they are sent a card of their own. Returns the id. */
  acceptIntroduction(mailbox: string, name: string): Promise<number>;
  /**
   * Dismiss an introduction with every request it carried. `hashes` are the
   * requests the user was shown; false (nothing deleted) if another arrived
   * meanwhile.
   */
  dismissIntroduction(mailbox: string, hashes: string[]): Promise<boolean>;
  /** Dismiss an introduction whose requests are all paid and confirmed. Whether it was dismissed. */
  dismissSettledIntroduction(mailbox: string, hashes: string[]): Promise<boolean>;

  /** Ask a contact to pay: a signed request on a fresh address, sent through the courier. */
  request(id: number, options?: { amount?: number; memo?: string }): Promise<{ request: string; hash: string }>;
  /** Take back a request sent to a contact. Refused while the contact is pending. */
  cancelRequest(id: number, hash: string): Promise<void>;
  /** The requests this wallet sent, oldest first. */
  sentRequests(): Promise<SentRequest[]>;
  /** The open requests contacts sent this wallet, oldest first: pay or dismiss each. */
  incomingRequests(): Promise<IncomingRequest[]>;
  /** Every request contacts sent, the settled ones included. */
  receivedRequests(): Promise<ReceivedRequest[]>;
  /** Dismiss a contact's request; they are sent a decline. */
  dismissRequest(hash: string): Promise<void>;

  /** The contact a payment to `request` goes to, or null: name them before paying. */
  payee(request: string): Promise<ContactRef | null>;
  /** The contact a payment to `request` can tell who paid ({@link Recipient.tell}), or null. */
  attribution(request: string): Promise<ContactRef | null>;
  /** Whether a payment to `request` can carry this wallet's card ({@link Recipient.attachCard}). */
  canAttachCard(request: string): Promise<boolean>;
  /** Whether payments to non-contacts carry this wallet's card by default. Off at first. */
  shareCard(): Promise<boolean>;
  setShareCard(on: boolean): Promise<void>;
}

/**
 * Which couriers this wallet uses. A courier is the mailbox service coins,
 * requests and contact messages travel through, sealed to the recipient.
 */
export interface Couriers {
  /** Name another courier in new requests and pull from it; null for none (payers then hand proofs over by hand). */
  set(courier: string | null): Promise<void>;
  /** Also collect mail at these couriers, for requests issued while another courier was set. Kept until `close`. */
  collectFrom(couriers: string[]): Promise<void>;
  /** The courier this wallet's cards name for contacts, or null. */
  forContacts(): Promise<string | null>;
  /**
   * Name `courier` in this wallet's cards for one contact, or for every
   * contact (which also sets the wallet's own courier). Each is told.
   */
  setForContacts(courier: string | null, options?: { contact?: number }): Promise<void>;
  /** One of this wallet's own requests, naming `courier` instead (null: none). Same address. */
  withCourier(request: string, courier: string | null): Promise<string>;
  /**
   * One of this wallet's own requests with another amount or memo; same
   * address and courier. A term left out stays as it is, and `null` removes
   * it (no amount: any amount). An amount is more than 0 sats.
   */
  withTerms(request: string, terms: { amount?: number | null; memo?: string | null }): Promise<string>;
}

/** Where a gift stands. `ready` carries the amount its coin states. */
export interface GiftStatus {
  status: "ready" | "not_ready" | "claimed";
  amount: number;
}

/**
 * What {@link Gifts.claim} did. `received`: the coin `coin` is in this
 * wallet; if the gift's own keyfile could not be removed from the storage
 * then, a `sync_error` event with the step `gift_cleanup` says so, and a
 * later claim of the gift answers `received` again and removes it. `landing`: the gift is on its way or its sweep is not confirmed
 * yet; call `claim` again. `already_claimed`: someone swept it. `empty`:
 * nothing is at the gift's address (not arrived, or expired at the courier).
 */
export type GiftClaim =
  | { status: "received"; coin: string }
  | { status: "landing" | "already_claimed" | "empty" };

/**
 * Gifts: coins paid to a throwaway account named by a secret. Whoever holds
 * the secret can sweep the coins into their wallet, so send it like cash (a
 * link, a QR code). The giver can claim an unclaimed gift back the same way.
 */
export interface Gifts {
  /**
   * Pay `amount` sats into the gift `secret` names ({@link Sdk.newGiftSecret}).
   * Store the secret before calling: once paid, only the secret reaches the
   * coins. Throws a {@link PaymentError}.
   */
  give(secret: string, amount: number | bigint, options?: PayOptions): Promise<{ ids: number[]; balance: number; landed: boolean }>;
  /** Sweep the gift into this wallet. Safe to repeat until it says `received`. */
  claim(secret: string, options?: PayOptions): Promise<GiftClaim>;
}

export type WalletEvent =
  | { type: "balance_update"; balance: number }
  | { type: "payment_confirmed"; transfer: Transfer }
  | { type: "payment_delivered"; transfer: Transfer }
  /**
   * To know what a coin paid for, go by the request: `transfer.counterparty`
   * is the address of the request it settled. `from` is the contact who said
   * they paid, by id, in the few cases the module reports one (a coin that
   * arrives already confirmed), else null.
   */
  | { type: "coin_received"; transfer: Transfer; from: number | null }
  /** A coin was handed to this wallet whose block has not landed: seen, not yet in the balance. */
  | { type: "coin_incoming"; coin: IncomingCoin }
  | { type: "ledger_state_updated" }
  /** Requests, introductions or contacts changed after a pull of the courier. */
  | { type: "mail_arrived" }
  /** The wallet was closed. */
  | { type: "closed" }
  /**
   * A step of the background sync failed; the next sync tries it again. Also
   * `gift_cleanup`: a gift claimed here is in the balance, but its own keyfile
   * could not be removed from the storage; the next claim of it removes it.
   */
  | { type: "sync_error"; step: string; error: unknown };

export type WalletEventType = WalletEvent["type"];

/** Thrown when the wallet (the one its name names) is already open, here or in another tab; in Node, when another process has the directory. */
export class WalletInUseError extends Error {
  constructor(message = "the wallet is already open, here or in another tab") {
    super(message);
    this.name = "WalletInUseError";
  }
}

/** Thrown when a wallet was to be opened, not made, and none is stored under its name. */
export class WalletNotFoundError extends Error {
  constructor(name: string | undefined) {
    super(name === undefined ? "no wallet is stored here" : `no wallet named "${name}" is stored here`);
    this.name = "WalletNotFoundError";
  }
}

// The parts of the wasm-bindgen module this file calls.
/* eslint-disable @typescript-eslint/no-explicit-any */
type Raw = any;
const STATIC_CALLS = [
  "create", "open", "restore", "exists", "stored_mnemonic", "clear_keyfile", "import_keyfile", "parse_request",
  "gift_secret", "gift_address", "gift_status", "prepare_gift_sweep", "sweep_gift", "clear_gift",
];
const WALLET_CALLS = [
  "subscribe", "address", "mnemonic", "balance", "history", "incoming", "request_status", "explorer_url",
  "export_keyfile", "new_request", "mint", "ratchet_pending", "holds_receipt", "pay", "publish", "ratchet",
  "refresh_publications", "deliver", "deliver_pending", "back_up", "receive", "status",
  "create_outgoing_coin", "update_ledger_state", "pending_nullifier", "identity", "prepare_handoff",
  "mark_handoff_shared",
  "give", "addresses", "contact_card", "with_courier", "with_terms", "set_courier", "set_collect_couriers",
  "contacts_courier", "set_contacts_courier", "public_card", "rotate_public_card", "add_contact", "contacts",
  "rename_contact", "remove_contact", "new_contact_card", "introductions", "accept_introduction",
  "dismiss_introduction", "dismiss_settled_introduction", "send_contact_request", "cancel_contact_request",
  "requests", "sent_requests", "received_requests", "dismiss_request", "payee", "attribution",
  "can_attach_card", "share_card", "set_share_card",
];

// The wallets this Node process holds, by lock name, where it has no Web Locks.
const heldHere = new Set<string>();
// Claims of a gift under way, by its address, whichever wallet of this page
// or process makes them: the gift's account is one, and signs one sweep.
const giftTurns = new Map<string, Promise<void>>();

// The storage `options` name, `undefined` for the page's own
// `localStorage` however it is named: `storage: localStorage`, and `null`,
// which the module too takes for none, are the default store, with its
// lock and its refusal of the app's wallet, and one storage with it.
// Anything else must be a storage, refused before anything is loaded.
function pageStorage(storage: WalletStorage | null | undefined): WalletStorage | undefined {
  if (storage === undefined || storage === null) return undefined;
  if (!inNode()) {
    try {
      if (storage === globalThis.localStorage) return undefined;
    } catch {
      // A page whose localStorage cannot be read: what was given is another store.
    }
  }
  const calls = ["getItem", "setItem", "removeItem"] as const;
  if ((typeof storage !== "object" && typeof storage !== "function") || calls.some((call) => typeof storage[call] !== "function")) {
    throw new TypeError("options.storage is a storage with getItem, setItem and removeItem: omit it for the page's localStorage");
  }
  return storage;
}

// Whether the wallet `options` name is the unnamed one of the page's
// `localStorage`; `options.storage` as `pageStorage` gives it.
function local(options: Chosen): boolean {
  return options.name === undefined && options.storage === undefined && !inNode();
}

// Whether this is Node.js (or a runtime that says it is Node), where the
// Node entry holds the wallet directory for the process: there, and only
// there, a lock taken in this process alone keeps others off the wallet.
function inNode(): boolean {
  return typeof (globalThis as any).process?.versions?.node === "string";
}

// The tabs of an origin share a gift's keyfile as its wallets do: a claim
// holds a Web Lock for its gift, the one the wallet app's claims take, since
// the app keeps a gift's keyfile under the same key. In Node the process
// holds the directory.
function giftLocked<T>(gift: string, claim: () => Promise<T>): Promise<T> {
  const locks = globalThis.navigator?.locks;
  if (locks) return locks.request(`glass-gift-${gift}`, claim);
  if (inNode()) return claim();
  return Promise.reject(new Error("this browser has no Web Locks: another tab could claim the same gift"));
}
// What the first `connect` chose: the storage, `undefined` being
// localStorage, and where its module came from and under which pin (the
// source and the pin, or "unpinned"). Each is reserved by the call that
// chooses it, and given back if that call fails before the module is loaded
// (`ranFromSource`) or the storage handed to it (`storageInUse`).
let chosenStorage: { storage: WalletStorage | undefined } | null = null;
let chosenLoad: string | null = null;
let ranFromSource = false;
let storageInUse = false;

/**
 * Take the lock, or throw {@link WalletInUseError}. Resolves with its release,
 * which resolves once the lock is free for the next taker.
 */
function takeLock(lock: string): Promise<() => Promise<void>> {
  const locks = globalThis.navigator?.locks;
  // Without Web Locks in Node, where the Node entry holds the directory for
  // the process, this process is still kept from opening the wallet twice.
  // A page without them is refused by `connect`: a second tab could not be
  // kept off the wallet.
  if (!locks) {
    if (!inNode()) return Promise.reject(new Error("this browser has no Web Locks: another tab could open the same wallet"));
    if (heldHere.has(lock)) return Promise.reject(new WalletInUseError());
    heldHere.add(lock);
    return Promise.resolve(async () => {
      heldHere.delete(lock);
    });
  }
  return new Promise((resolve, reject) => {
    const done: Promise<void> = locks.request(lock, { ifAvailable: true }, (lock) => {
      if (!lock) {
        reject(new WalletInUseError());
        return;
      }
      return new Promise<void>((release) => resolve(() => (release(), done)));
    });
    done.catch(reject);
  });
}

// Where there are no Web Locks: the turn of the last call that took the storage.
let storeTurn: Promise<unknown> = Promise.resolve();

/**
 * Run `call` holding the lock over the whole storage, waiting for it.
 *
 * The module records which name a storage keeps each wallet under
 * (`glass_wallet_name_<identity>`) and refuses a wallet it already keeps
 * under another, but its check and the writes after it are not one step
 * across tabs or processes, and `open` loads a keyfile before it claims it.
 * So every `create`, `open`, `restore`, `import_keyfile` and `clear_keyfile`
 * runs under one lock for the storage, whichever wallet it names: two tabs
 * importing one wallet under two names take turns, and the second is refused.
 *
 * A wallet's own lock ({@link takeLock}) is taken first, without waiting, and
 * this one after it, only for the call: it is never held while a wallet is
 * open, nor while a wallet's lock is asked for, so the two cannot deadlock.
 * Each change takes it once; it is never asked for again inside `call`, which
 * would wait on itself. Without Web Locks a page is refused, since another
 * tab could change the same storage; in Node it orders the calls of this
 * process, and another process is kept off the directory by its own lock
 * (`./node.js`).
 */
function storeLocked<T>(call: () => Promise<T> | T): Promise<T> {
  const locks = globalThis.navigator?.locks;
  if (locks) return locks.request(STORE_LOCK, async () => call());
  if (!inNode()) return Promise.reject(new Error("this browser has no Web Locks: another tab could change the same storage"));
  const run = storeTurn.then(
    () => call(),
    () => call(),
  );
  storeTurn = run.catch(() => {});
  return run;
}

const closedError = () => new Error("the wallet is closed");

/**
 * @internal The longest delay a timer holds, in a page as in Node: a longer
 * one fires at once.
 */
export const MAX_TIMER_MS = 2_147_483_647;

// The longest wait the module takes: it reads `waitMs` as an unsigned 32-bit
// number, and a longer one would wrap around to a short one.
const MAX_WAIT_MS = 4_294_967_295;

/** @internal `waitMs` as the module takes it, `fallback` if not given; refused if it cannot. */
export function waitTime(value: number | undefined, fallback: number): number {
  if (value === undefined) return fallback;
  if (typeof value !== "number" || !(value >= 0 && value <= MAX_WAIT_MS)) {
    throw new TypeError(`waitMs is a number of milliseconds from 0 to ${MAX_WAIT_MS} (about 49 days)`);
  }
  return Math.floor(value);
}

function sats(amount: number | bigint, what: string): bigint {
  const whole = typeof amount === "bigint" ? amount >= 0n && amount <= BigInt(Number.MAX_SAFE_INTEGER) : Number.isSafeInteger(amount) && amount >= 0;
  if (!whole) throw new TypeError(`${what} must be a whole number of sats`);
  return BigInt(amount);
}

// An amount to pay, ask for or give: a transfer of nothing would still take
// the account's one transaction of a block.
function payable(amount: number | bigint, what: string): bigint {
  const value = sats(amount, what);
  if (value === 0n) throw new TypeError(`${what} must be more than 0 sats`);
  return value;
}

/**
 * The payment request a caller's text names. A pay link ({@link Sdk.payLink}:
 * an http or https URL whose fragment carries `pay=`) gives the request
 * after `pay=`, URI-decoded; any other text is the request itself, trimmed.
 */
export function requestText(text: string): string {
  const trimmed = text.trim();
  const hash = trimmed.indexOf("#");
  if (!/^https?:\/\//i.test(trimmed) || hash < 0) return trimmed;
  const pay = trimmed
    .slice(hash + 1)
    .split("&")
    .find((part) => part.startsWith("pay="));
  if (pay === undefined) return trimmed;
  try {
    return decodeURIComponent(pay.slice("pay=".length)).trim();
  } catch {
    // Not URI-encoded as a link is: the module refuses it as it stands.
    return trimmed;
  }
}

/** What a source's `manifest.json` says: the module's two files, relative to it, and the network. */
interface Manifest {
  glue: string;
  wasm: string;
  network: NetworkConfig;
}

async function readManifest(source: URL): Promise<Manifest> {
  const response = await fetch(new URL("manifest.json", source), { cache: "no-cache" });
  if (!response.ok) throw new Error(`could not load the wallet module's manifest from ${source.href}: HTTP ${response.status}`);
  const manifest = await response.json();
  if (typeof manifest?.glue !== "string" || typeof manifest?.wasm !== "string" || !manifest.network) {
    throw new Error(`${source.href}manifest.json does not describe a wallet module`);
  }
  return manifest;
}

/**
 * A build's hash, hex: the SHA-256 of the two files' own SHA-256s, in hex,
 * glue then wasm, each followed by a newline. The host names the build's
 * directory by its first 16 digits (web/build.mjs, and a deploy checks the
 * builds it keeps against it), and each file is bound whole, so no bytes can
 * move from one to the other under the same hash.
 */
export async function moduleHash(glue: Uint8Array, wasm: Uint8Array): Promise<string> {
  const hex = (hash: ArrayBuffer) => Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
  const sha256 = async (bytes: Uint8Array) => hex(await crypto.subtle.digest("SHA-256", bytes as BufferSource));
  return sha256(new TextEncoder().encode(`${await sha256(glue)}\n${await sha256(wasm)}\n`));
}

/** Where a source keeps the build `hash` names: the two files of the directory its first 16 digits name. */
export function pinnedFiles(hash: string): { glue: string; wasm: string } {
  if (typeof hash !== "string" || !/^[0-9a-f]{64}$/.test(hash)) {
    throw new TypeError("options.moduleHash is the 64 hex digits of a wallet module's hash");
  }
  const directory = hash.slice(0, 16);
  return { glue: `${directory}/glass_wallet.js`, wasm: `${directory}/glass_wallet_bg.wasm` };
}

async function fetched(url: URL): Promise<Uint8Array> {
  const response = await fetch(url);
  if (!response.ok) throw new Error(`could not load ${url.href}: HTTP ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

/** The hash of the build `source` serves now, to pin with `moduleHash` once that build is one you trust. */
export async function servedModuleHash(source: string = DEFAULT_SOURCE): Promise<string> {
  const base = new URL(source, globalThis.location?.href);
  if (!base.pathname.endsWith("/")) base.pathname += "/";
  const manifest = await readManifest(base);
  const [glue, wasm] = await Promise.all([fetched(new URL(manifest.glue, base)), fetched(new URL(manifest.wasm, base))]);
  return moduleHash(glue, wasm);
}

// The builds loaded by their hash, once each: a second import of the same
// bytes would be a second module, with a state of its own.
const pinned = new Map<string, Promise<Raw>>();

// The build `hash` names, checked against it before any of it runs.
function loadPinned(source: URL, hash: string): Promise<Raw> {
  const key = `${source.href} ${hash}`;
  let loading = pinned.get(key);
  if (!loading) {
    loading = (async () => {
      const files = pinnedFiles(hash);
      const [glue, wasm] = await Promise.all([fetched(new URL(files.glue, source)), fetched(new URL(files.wasm, source))]);
      if ((await moduleHash(glue, wasm)) !== hash) {
        throw new Error(`the wallet module at ${new URL(files.glue, source).href} is not the build options.moduleHash names: it was not run`);
      }
      const url = URL.createObjectURL(new Blob([glue as BlobPart], { type: "text/javascript" }));
      try {
        const module = await import(/* webpackIgnore: true */ /* @vite-ignore */ url);
        await module.default({ module_or_path: wasm });
        return module;
      } finally {
        URL.revokeObjectURL(url);
      }
    })();
    pinned.set(key, loading);
    loading.catch(() => pinned.delete(key));
  }
  return loading;
}

// The unpinned loads, once per source: calls made together share one, and
// a later call gets the module the first one loaded, never a second module
// with a state of its own when the source has moved to a new build since.
const unpinned = new Map<string, Promise<{ module: Raw; manifest: Manifest }>>();

function loadUnpinned(source: URL): Promise<{ module: Raw; manifest: Manifest }> {
  let loading = unpinned.get(source.href);
  if (!loading) {
    loading = load(source);
    unpinned.set(source.href, loading);
    loading.catch(() => unpinned.delete(source.href));
  }
  return loading;
}

// The module the manifest names: its glue and its wasm are of one build,
// since one reading of the manifest names both.
async function load(source: URL): Promise<{ module: Raw; manifest: Manifest }> {
  let manifest = await readManifest(source);
  for (let attempt = 0; ; attempt++) {
    try {
      const module = await import(/* webpackIgnore: true */ /* @vite-ignore */ new URL(manifest.glue, source).href);
      await module.default({ module_or_path: new URL(manifest.wasm, source) });
      return { module, manifest };
    } catch (e) {
      // A deploy since the manifest was read removed the files it named: the manifest now names the new ones.
      const now = await readManifest(source);
      if (attempt > 0 || (now.glue === manifest.glue && now.wasm === manifest.wasm)) throw e;
      manifest = now;
    }
  }
}

/**
 * Load the wallet module and the network description. A page loads it from
 * one source, under one `moduleHash` or none, and keeps one storage: a later
 * call that names another is refused.
 */
export async function connect(given: ConnectOptions = {}): Promise<Sdk> {
  const options: Chosen = { ...given, storage: pageStorage(given.storage) };
  // Web Locks, which keep a second tab off the wallet, exist only there.
  if (globalThis.isSecureContext === false) {
    throw new Error("the wallet needs a secure context (https or localhost): this page could not keep a second tab from opening it");
  }
  if (!globalThis.navigator?.locks && !inNode()) {
    throw new Error("the wallet needs Web Locks, which this browser does not have: it could not keep a second tab from opening it");
  }
  // Refused before anything is loaded, as the module itself would refuse it.
  if (options.name !== undefined && (typeof options.name !== "string" || !/^[A-Za-z0-9_-]{1,64}$/.test(options.name))) {
    throw new TypeError("a wallet's name is 1 to 64 of the characters A-Z, a-z, 0-9, _ and -");
  }
  const source = new URL(options.source ?? DEFAULT_SOURCE, globalThis.location?.href);
  if (!source.pathname.endsWith("/")) source.pathname += "/";
  if (local(options)) refuseAppWallet(options.walletUrl ?? new URL("..", source).href);
  let module = options.module as Raw;
  let network = options.network;
  // A pinned page that made one call without its pin would run whatever the
  // source serves, beside the wallet's keys: the first load decides. The
  // module keeps one storage for the whole page or process, and a wallet
  // open on one must never be saved into another: the first choice stays.
  // Both are checked and reserved before anything is awaited, so that two
  // calls made together cannot both load and run what each names.
  const loaded = module ? null : `${source.href} ${options.moduleHash ?? "unpinned"}`;
  if (loaded !== null && chosenLoad !== null && chosenLoad !== loaded) {
    throw new Error("this page already loaded the wallet module from another source or under another moduleHash: name the same in every call");
  }
  if (chosenStorage && chosenStorage.storage !== options.storage) {
    throw new Error("this page already keeps its wallet in another storage: connect with the same one");
  }
  const reservedLoad = loaded !== null && chosenLoad === null;
  if (reservedLoad) chosenLoad = loaded;
  const reservedStorage = chosenStorage === null;
  if (reservedStorage) chosenStorage = { storage: options.storage };
  try {
    if (!module && options.moduleHash !== undefined) {
      module = await loadPinned(source, options.moduleHash);
    } else if (!module) {
      const named = await loadUnpinned(source);
      module = named.module;
      network ??= named.manifest.network;
    }
    if (loaded !== null) ranFromSource = true;
    return await checked(module, network, source, options);
  } catch (e) {
    // What was not used yet is free again: with nothing loaded a later call
    // may name another source or pin, and with the module given no storage
    // another storage.
    if (reservedLoad && !ranFromSource && chosenLoad === loaded) chosenLoad = null;
    if (reservedStorage && !storageInUse) chosenStorage = null;
    throw e;
  }
}

// `connect`'s options with the storage as `pageStorage` gives it.
type Chosen = ConnectOptions & { storage?: WalletStorage };

// The module loaded for `connect`, checked and given the storage.
async function checked(module: Raw, network: NetworkConfig | undefined, source: URL, options: Chosen): Promise<Sdk> {
  const GlassWallet = module.GlassWallet;
  // A module from before named wallets has every call above, but its calls
  // take no name: a named wallet would silently be the unnamed one. Its
  // static calls declare their parameters, and only such a module's
  // `exists` takes none.
  if (options.name !== undefined && (typeof GlassWallet?.use_storage !== "function" || !(GlassWallet.exists?.length >= 1))) {
    throw new Error(`the wallet module at ${source.href} keeps one wallet only: it does not take options.name yet`);
  }
  const missing = [
    ...STATIC_CALLS.filter((name) => typeof GlassWallet?.[name] !== "function"),
    ...WALLET_CALLS.filter((name) => typeof GlassWallet?.prototype?.[name] !== "function"),
  ];
  if (missing.length) {
    throw new Error(`this SDK is out of date for the wallet module at ${source.href} (missing: ${missing.join(", ")})`);
  }
  // Asked again: a reservation of a call that failed meanwhile may have gone.
  if (chosenStorage && chosenStorage.storage !== options.storage) {
    throw new Error("this page already keeps its wallet in another storage: connect with the same one");
  }
  if (typeof GlassWallet.use_storage === "function") GlassWallet.use_storage(options.storage);
  else if (options.storage) throw new Error(`the wallet module at ${source.href} does not take a storage yet`);
  chosenStorage = { storage: options.storage };
  storageInUse = true;
  network ??= (await readManifest(source)).network;
  const walletUrl = options.walletUrl ?? new URL("..", source).href;
  return new Sdk(GlassWallet, { ...network, backup: network.backup ?? network.courier }, walletUrl, options.name, local(options));
}

/** The loaded wallet module: make, open or restore one wallet of the storage, the one `name` names. */
export class Sdk {
  readonly #module: Raw;
  /** The network this SDK talks to. */
  readonly network: NetworkConfig;
  /** Which wallet of the storage; `undefined` for the unnamed one. */
  readonly name: string | undefined;

  readonly #walletUrl: string;

  /** @internal Use {@link connect}. */
  constructor(module: unknown, network: NetworkConfig, walletUrl: string, name?: string, local = false) {
    this.#module = module;
    this.network = network;
    this.#walletUrl = walletUrl;
    this.name = name;
    this.#local = local;
  }

  // Whether this is the unnamed wallet of the page's `localStorage`.
  readonly #local: boolean;

  // Take the wallet's lock. The app's marks are looked at again under it,
  // since an app tab may have made its wallet since `connect`.
  async #lock(): Promise<() => Promise<void>> {
    const release = await takeLock(lockName(this.name, this.#local));
    if (this.#local) {
      try {
        refuseAppWallet(this.#walletUrl);
      } catch (e) {
        await release();
        throw e;
      }
    }
    return release;
  }

  /**
   * A link that opens the network's wallet app with `request` ready to pay:
   * for a button or a QR code, so a visitor pays from the wallet they already
   * have. The request stays after the `#` and never reaches a server.
   */
  payLink(request: string): string {
    return `${this.#walletUrl}#pay=${request.trim()}`;
  }

  // Refuse to store over anything stored here unless `replace` says it may
  // go. The module lets a keyfile it cannot read go without `replace`, and a
  // newer version's keyfile is just that: it may hold coins. Called under
  // the wallet's lock and the storage-wide one, so nothing is stored here
  // meanwhile by this page, another tab or this process.
  #mayStore(replace: boolean): void {
    if (!replace && this.#module.exists(this.name)) {
      throw new Error("a wallet, or a keyfile this version cannot read, is stored here: pass replace to put this one in its place");
    }
  }

  /** Whether the storage holds this wallet. */
  hasWallet(): boolean {
    return this.#module.exists(this.name);
  }

  /** The backup words of the stored wallet without opening it; null without one. */
  storedMnemonic(): string | null {
    return this.#module.stored_mnemonic(this.name) ?? null;
  }

  // The stored wallet's words; `undefined` if they cannot be read, as a
  // newer version's keyfile may not be.
  #storedWords(): string | null | undefined {
    try {
      return this.#module.stored_mnemonic(this.name) ?? null;
    } catch {
      return undefined;
    }
  }

  // Take the wallet's lock, open what `open` gives under the storage-wide
  // one too, and hand the wallet its lock; on any failure the lock is let go.
  async #opened<T>(open: () => Promise<{ raw: Raw; also: T }>): Promise<{ wallet: Wallet; also: T }> {
    const release = await this.#lock();
    try {
      const { raw, also } = await storeLocked(open);
      return { wallet: new Wallet(raw, this, this.#module, release), also };
    } catch (e) {
      await release();
      throw e;
    }
  }

  // Under both locks: restore the wallet `words` name over what is stored
  // here (only with `replace` if anything is) and open it.
  async #restore(words: string, replace: boolean): Promise<Raw> {
    this.#mayStore(replace);
    await this.#module.restore(this.network, words, replace, this.name);
    return this.#module.open(this.network, this.name);
  }

  /** Make a new wallet. Refused while one is stored: `deleteWallet` first. */
  async createWallet(): Promise<CreatedWallet> {
    const { wallet, also } = await this.#opened(async () => {
      const created = await this.#module.create(this.network, this.name);
      return { raw: created.wallet, also: created };
    });
    return { wallet, mnemonic: also.mnemonic, address: also.address };
  }

  /** Open the stored wallet. Throws {@link WalletInUseError} if it is open already. */
  async openWallet(): Promise<Wallet> {
    return (await this.#opened(async () => ({ raw: await this.#module.open(this.network, this.name), also: null }))).wallet;
  }

  /**
   * Open the wallet this name keeps, make one, or bring one back from its
   * words, deciding which with nothing else able to change the storage in
   * between: what is stored is read holding the wallet's lock and then the
   * storage's lock ({@link storeLocked}), and the open, create or restore
   * runs under the same hold. Read before the locks, another tab or process
   * could replace the wallet before it is opened, and a call given one
   * wallet's words would open the other.
   *
   * - No `words`: the stored wallet is opened; with none, a new one is made
   *   (its words are `mnemonic`), or with `create: false` this throws
   *   {@link WalletNotFoundError}.
   * - `words`: the stored wallet is opened if it is that one; else it is
   *   restored as {@link restoreWallet} does, refused before the backup is
   *   fetched if anything is stored here and `replace` was not given:
   *   another wallet, or a keyfile this version cannot read, as a newer
   *   version's may be. The same words, but a wallet that will not open (one
   *   of another network), are restored over only with `replace`.
   *
   * The storage's lock is let go of before this returns, the wallet's lock
   * stays with the open wallet.
   */
  async initializeWallet(
    words: string | undefined,
    options: { replace?: boolean; create?: boolean } = {},
  ): Promise<{ wallet: Wallet; mnemonic?: string }> {
    const replace = options.replace === true;
    const given = words?.trim().split(/\s+/).join(" ");
    const { wallet, also } = await this.#opened(async (): Promise<{ raw: Raw; also: string | undefined }> => {
      if (given === undefined) {
        if (this.#module.exists(this.name)) return { raw: await this.#module.open(this.network, this.name), also: undefined };
        if (options.create === false) throw new WalletNotFoundError(this.name);
        const created = await this.#module.create(this.network, this.name);
        return { raw: created.wallet, also: created.mnemonic as string };
      }
      const stored = this.#module.exists(this.name) ? this.#storedWords() : null;
      if (stored === given) {
        try {
          return { raw: await this.#module.open(this.network, this.name), also: undefined };
        } catch (e) {
          if (!replace) throw e;
        }
      }
      return { raw: await this.#restore(given, replace), also: undefined };
    });
    return { wallet, mnemonic: also };
  }

  /**
   * Bring a wallet back from its 12 words and its encrypted backup at the
   * network's courier, and open it. Whatever is stored here, a wallet or a
   * keyfile this version cannot read, is replaced only with `replace: true`.
   */
  async restoreWallet(words: string, options: { replace?: boolean } = {}): Promise<Wallet> {
    const given = words.trim().split(/\s+/).join(" ");
    return (await this.#opened(async () => ({ raw: await this.#restore(given, options.replace === true), also: null }))).wallet;
  }

  /**
   * Store a keyfile from {@link Wallet.exportKeyfile}; `openWallet` it then.
   * Whatever is stored here, a wallet or a keyfile this version cannot read,
   * is replaced only with `replace: true`.
   */
  async importKeyfile(bytes: Uint8Array, options: { replace?: boolean } = {}): Promise<void> {
    const release = await this.#lock();
    try {
      await storeLocked(async () => {
        this.#mayStore(options.replace === true);
        this.#module.import_keyfile(this.network, bytes, options.replace === true, this.name);
      });
    } finally {
      await release();
    }
  }

  /**
   * Remove the stored wallet. Its coins are lost for good unless the 12
   * words (with a backup made) or an exported keyfile are kept.
   */
  async deleteWallet(): Promise<void> {
    const release = await this.#lock();
    try {
      await storeLocked(async () => this.#module.clear_keyfile(this.name));
    } finally {
      await release();
    }
  }

  /**
   * Read a payment request, or the one a pay link carries, and check its
   * signature. Throws if it is not one for this network.
   */
  parseRequest(request: string): ParsedRequest {
    return this.#module.parse_request(this.network, requestText(request));
  }

  /** A new gift secret, 32 hex digits. Store it before {@link Gifts.give}. */
  newGiftSecret(): string {
    return this.#module.gift_secret();
  }

  /** The address of the gift a secret names on this network, hex. */
  giftAddress(secret: string): string {
    return this.#module.gift_address(this.network, secret.trim());
  }

  /** Where a gift stands. Needs no wallet. */
  giftStatus(secret: string): Promise<GiftStatus> {
    return this.#module.gift_status(this.network, secret.trim());
  }
}

/** An open wallet. Every method waits for the calls made before it. */
export class Wallet {
  /**
   * The underlying wasm-bindgen wallet, for what this API does not cover.
   * Calls on it are not queued, and it is freed by {@link close}: unusable
   * after.
   */
  readonly raw: unknown;
  readonly #raw: Raw;
  readonly #sdk: Sdk;
  readonly #module: Raw;
  #collect: string[] = [];
  #addresses = new Set<string>();
  #claims = new Map<string, Promise<GiftClaim>>();
  #syncing: Promise<void> | null = null;
  // The pending transaction its publisher refused for want of durable storage.
  #paused: string | null = null;
  #pausedAt = 0;
  #closing: Promise<void> | null = null;
  // Set as `close` is called: from then on new calls are refused (`#call`).
  #closed = false;
  // An event of the module is being passed on to the listeners.
  #passing = false;
  // Gifts given, accepted and under way outside the queue.
  #outside = new Set<Promise<unknown>>();
  #inCall = false;
  #raised: any[] = [];
  #payers = new Map<string, number>();
  #release: (() => Promise<void>) | null;
  #queue: Promise<unknown> = Promise.resolve();
  #listeners = new Map<WalletEventType, Set<(event: any) => void>>();
  #timer: ReturnType<typeof setTimeout> | null = null;
  #loop: object | null = null;

  /** The payment flow one step at a time; see {@link Steps}. */
  readonly steps: Steps = {
    createCoin: ({ to, amount }) => this.#call((raw) => raw.create_outgoing_coin(requestText(to), sats(amount, "amount"))),
    publish: () =>
      this.#call(async (raw) => {
        const published = await raw.publish();
        this.#paused = null;
        return published;
      }),
    ratchet: (options = {}) => this.#call((raw) => raw.ratchet(options.observeOnly === true)),
    ratchetPending: () => this.#call((raw) => raw.ratchet_pending()),
    holdsReceipt: () => this.#call((raw) => raw.holds_receipt()),
    pendingNullifier: () => this.#call((raw) => raw.pending_nullifier() ?? null),
    deliver: (id, destination) =>
      this.#call(async (raw) => {
        const payment = sats(id, "id");
        if (destination) return raw.deliver(payment, destination);
        const courier = (raw.history() as Transfer[]).find((t) => t.id === id)?.courier;
        if (!courier) throw new Error(`payment ${id} names no courier: pass one, or "download"`);
        return raw.deliver(payment, { courier });
      }),
    deliverPending: () => this.#call((raw) => raw.deliver_pending()),
    refreshPublications: () => this.#call((raw) => raw.refresh_publications()),
    updateLedgerState: () => this.#call((raw) => raw.update_ledger_state()),
    backUp: () => this.#call((raw) => raw.back_up()),
  };

  /** Contacts, and the requests and introductions exchanged with them; see {@link Contacts}. */
  readonly contacts: Contacts = {
    publicCard: () => this.#call((raw) => raw.public_card()),
    rotatePublicCard: () => this.#call((raw) => raw.rotate_public_card()),
    list: () => this.#call((raw) => raw.contacts()),
    add: (name, card) => this.#call((raw) => raw.add_contact(name, card.trim())),
    rename: (id, name) => this.#call((raw) => raw.rename_contact(id, name)),
    remove: (id) => this.#call((raw) => raw.remove_contact(id)),
    newCard: (id) => this.#call((raw) => raw.new_contact_card(id)),
    introductions: () => this.#call((raw) => raw.introductions()),
    acceptIntroduction: (mailbox, name) => this.#call((raw) => raw.accept_introduction(mailbox, name)),
    dismissIntroduction: (mailbox, hashes) => this.#call((raw) => raw.dismiss_introduction(mailbox, hashes)),
    dismissSettledIntroduction: (mailbox, hashes) =>
      this.#call((raw) => raw.dismiss_settled_introduction(mailbox, hashes)),
    request: (id, options = {}) =>
      this.#call((raw) =>
        raw.send_contact_request(id, options.amount === undefined ? undefined : sats(options.amount, "amount"), options.memo),
      ),
    cancelRequest: (id, hash) => this.#call((raw) => raw.cancel_contact_request(id, hash)),
    sentRequests: () => this.#call((raw) => raw.sent_requests()),
    incomingRequests: () => this.#call((raw) => raw.requests()),
    receivedRequests: () => this.#call((raw) => raw.received_requests()),
    dismissRequest: (hash) => this.#call((raw) => raw.dismiss_request(hash)),
    payee: (request) => this.#call((raw) => raw.payee(requestText(request)) ?? null),
    attribution: (request) => this.#call((raw) => raw.attribution(requestText(request)) ?? null),
    canAttachCard: (request) => this.#call((raw) => raw.can_attach_card(requestText(request))),
    shareCard: () => this.#call((raw) => raw.share_card()),
    setShareCard: (on) => this.#call((raw) => raw.set_share_card(on)),
  };

  /** Which couriers the wallet uses; see {@link Couriers}. */
  readonly couriers: Couriers = {
    set: (courier) => this.#call((raw) => raw.set_courier(courier ?? undefined)),
    collectFrom: (couriers) =>
      this.#call((raw) => {
        this.#collect = [...couriers];
        raw.set_collect_couriers(this.#collect);
      }),
    forContacts: () => this.#call((raw) => raw.contacts_courier() ?? null),
    setForContacts: (courier, options = {}) =>
      this.#call((raw) => raw.set_contacts_courier(options.contact, courier ?? undefined)),
    withCourier: (request, courier) => this.#call((raw) => raw.with_courier(requestText(request), courier ?? undefined)),
    withTerms: (request, terms) =>
      this.#call((raw) => {
        // The module replaces both terms, so the one not named is read from the request.
        const text = requestText(request);
        const now = this.#sdk.parseRequest(text);
        const amount = terms.amount === undefined ? now.amount : terms.amount;
        const memo = terms.memo === undefined ? now.memo : terms.memo;
        return raw.with_terms(text, amount == null ? undefined : payable(amount, "amount"), memo ?? undefined);
      }),
  };

  /** Gifts: coins anyone holding a secret can sweep; see {@link Gifts}. */
  readonly gifts: Gifts = {
    give: (secret, amount, options = {}) => {
      if (this.#closed) return Promise.reject(Object.assign(closedError(), { paymentOutcome: "not-made" }));
      let waitMs: number;
      try {
        waitMs = waitTime(options.waitMs, 0);
      } catch (e) {
        return Promise.reject(Object.assign(e as Error, { paymentOutcome: "not-made" }));
      }
      // Accepted as it is called: it is made even if the wallet is closed
      // meanwhile, and `close` waits for it.
      return this.#accept(
        (async () => {
          let outcome: PaymentError["paymentOutcome"] = "not-made";
          try {
            const courier = this.#sdk.network.courier;
            if (!courier) throw new Error("this network has no courier to deliver a gift through");
            const value = payable(amount, "amount");
            // A gift's account signs its sweep once. Coins paid to it after
            // that could never be swept: they would be lost.
            if ((await this.#sdk.giftStatus(secret)).status === "claimed") {
              throw new Error("this gift was claimed already, and what is given to it now could not be claimed: make a new secret");
            }
            return await this.#call((raw) => {
              outcome = "unknown";
              return raw.give(secret.trim(), courier, value, waitMs);
            }, true);
          } catch (e: any) {
            if (e && typeof e === "object" && !e.paymentOutcome) e.paymentOutcome = outcome;
            throw e;
          }
        })(),
      );
    },
    claim: (secret, options = {}) => {
      if (this.#closed) return Promise.reject(closedError());
      // A gift's account signs its sweep once: two claims of one gift at the
      // same time would sign two, and the first one's coin could be lost.
      // This wallet's are one claim; another wallet's waits for it, and
      // then finds the gift as that claim left it.
      secret = secret.trim();
      // Read as the call is made, not once its turn comes.
      let waitMs: number;
      let gift: string;
      try {
        waitMs = waitTime(options.waitMs, 120_000);
        gift = this.#sdk.giftAddress(secret);
      } catch (e) {
        return Promise.reject(e);
      }
      let claim = this.#claims.get(gift);
      if (!claim) {
        const run = (giftTurns.get(gift) ?? Promise.resolve()).then(() => giftLocked(gift, () => this.#claim(secret, { waitMs })));
        const turn: Promise<void> = run
          .then(
            () => {},
            () => {},
          )
          .then(() => {
            if (giftTurns.get(gift) === turn) giftTurns.delete(gift);
          });
        giftTurns.set(gift, turn);
        // Accepted as it is called: `close` waits for it.
        claim = run.finally(() => this.#claims.delete(gift));
        this.#claims.set(gift, claim);
      }
      return claim;
    },
  };

  async #claim(secret: string, options: PayOptions): Promise<GiftClaim> {
    const network = this.#sdk.network;
    const courier = network.courier;
    if (!courier) throw new Error("this network has no courier to receive a gift through");
    try {
      // Fetching, publishing and delivering run outside the wallet's turn;
      // choosing the destination and signing run inside it.
      let swept;
      for (let round = 0; ; round++) {
        const prepared = await this.#module.prepare_gift_sweep(network, secret);
        if (prepared) {
          try {
            await this.#call(async (raw) => {
              // A sweep saved unsigned already has its destination, which must be this wallet's.
              const recipient: string | undefined = prepared.recipient();
              let destination: string;
              if (recipient != null) {
                const index = (raw.addresses() as string[]).indexOf(recipient);
                if (index < 0) throw new Error("this gift's sweep was prepared for another wallet: restore that wallet to finish it");
                destination = raw.contact_card(index);
              } else {
                destination = await raw.new_request(undefined, undefined);
              }
              await prepared.sign(raw.with_courier(destination, courier));
            }, true);
          } finally {
            prepared.free();
          }
        }
        try {
          swept = await this.#module.sweep_gift(network, secret, options.waitMs ?? 120_000);
          break;
        } catch (e: any) {
          // The signature went stale before it was published: sign again, once.
          if (e?.giftCode !== "SweepUnsigned" || round > 0) throw e;
        }
      }
      const coin: string | undefined = swept.coin;
      if (!swept.delivered || !coin) return { status: "landing" };
      const credited = await this.#call(async (raw) => {
        const has = () => (raw.history() as Transfer[]).some((t) => t.direction === "received" && t.coin === coin);
        if (has()) return true;
        // The sweep went to the network's courier, whichever this wallet names now.
        raw.set_collect_couriers(this.#collected(raw));
        await this.#pull(raw);
        return has();
      }, true);
      if (!credited) return { status: "landing" };
      // The gift's own keyfile is kept until its coin is credited here. The
      // coin is in the balance now, whatever removing it does: a storage
      // that refuses is said as a `sync_error` ("gift_cleanup"), and the
      // keyfile kept lets a later claim of this gift answer `received`
      // again and remove it then.
      try {
        this.#module.clear_gift(network, secret);
      } catch (error) {
        this.#emit({ type: "sync_error", step: "gift_cleanup", error });
      }
      return { status: "received", coin };
    } catch (e: any) {
      if (e?.giftCode === "AlreadySwept") return { status: "already_claimed" };
      if (e?.giftCode === "NothingToSweep") return { status: "empty" };
      throw e;
    }
  }

  // Every courier mail may wait at: those named to collect, the one the
  // contacts' cards name (a restored wallet has not chosen it) and the
  // network's, which requests and gifts made before a change still name.
  #collected(raw: Raw): string[] {
    const couriers = [...this.#collect, raw.contacts_courier() as string | undefined, this.#sdk.network.courier];
    return [...new Set(couriers.filter((courier): courier is string => Boolean(courier)))];
  }

  /** @internal Use {@link Sdk.openWallet}, {@link Sdk.createWallet} or {@link Sdk.restoreWallet}. */
  constructor(raw: unknown, sdk: Sdk, module: unknown, release: () => Promise<void>) {
    this.raw = raw;
    this.#raw = raw;
    this.#sdk = sdk;
    this.#module = module;
    this.#release = release;
    // The module raises an event while the call that caused it still holds
    // the wallet: it is passed on once that call has finished.
    this.#raw.subscribe((event: any) => {
      if (this.#inCall) this.#raised.push(event);
      else this.#pass(event);
    });
  }

  // Queue a call. Once `close` was called only work accepted before it may
  // queue more (`accepted`: a gift given or claimed, or what a listener
  // asks as an event is passed on); every other call is refused at once.
  #call<T>(fn: (raw: Raw) => T | Promise<T>, accepted = false): Promise<T> {
    if (this.#closed && !accepted && !this.#passing) return Promise.reject(closedError());
    const run = this.#queue.then(async () => {
      if (!this.#release) throw new Error("the wallet is closed");
      this.#inCall = true;
      try {
        return await fn(this.#raw);
      } finally {
        this.#inCall = false;
        for (const event of this.#raised.splice(0)) this.#pass(event);
      }
    });
    this.#queue = run.catch(() => {});
    return run;
  }

  // The module's event has every field, null where it does not apply.
  #pass({ type, balance, transfer }: any): void {
    const passing = this.#passing;
    this.#passing = true;
    try {
      if (type === "balance_update") this.#emit({ type, balance });
      else if (type === "ledger_state_updated") this.#emit({ type });
      else if (type === "coin_received") this.#emit({ type, transfer, from: this.#payers.get(transfer.coin) ?? null });
      else this.#emit({ type, transfer });
    } finally {
      this.#passing = passing;
    }
  }

  // Track work accepted outside the queue, which `close` waits for.
  #accept<T>(work: Promise<T>): Promise<T> {
    this.#outside.add(work);
    const done = () => void this.#outside.delete(work);
    work.then(done, done);
    return work;
  }

  // Pull the courier, or credit a handed-over proof, keeping who said they paid.
  async #pull(raw: Raw, proof?: string): Promise<ReceiveResult> {
    const result: ReceiveResult = await raw.receive(proof);
    for (const r of result.received) if (r.from != null) this.#payers.set(r.transfer.coin, r.from);
    return result;
  }

  #emit(event: WalletEvent): void {
    for (const listener of this.#listeners.get(event.type) ?? []) {
      try {
        // An async listener's failure is its own: left unhandled, it would end a Node process.
        const returned: unknown = listener(event);
        if (returned instanceof Promise) returned.catch((e) => console.error(e));
      } catch (e) {
        console.error(e);
      }
    }
  }

  /** Call `listener` on every event of `type`. Returns a function that stops it. */
  on<T extends WalletEventType>(type: T, listener: (event: Extract<WalletEvent, { type: T }>) => void): () => void {
    let listeners = this.#listeners.get(type);
    if (!listeners) this.#listeners.set(type, (listeners = new Set()));
    listeners.add(listener);
    return () => listeners.delete(listener);
  }

  /** The balance in sats: coins received and confirmed, less payments made. */
  balance(): Promise<number> {
    return this.#call((raw) => Number(raw.balance()));
  }

  /** Every payment sent and coin received, newest first. */
  history(): Promise<Transfer[]> {
    return this.#call((raw) => raw.history());
  }

  /** Coins handed to this wallet whose block has not landed: not yet in the balance. */
  incoming(): Promise<IncomingCoin[]> {
    return this.#call((raw) => raw.incoming());
  }

  /** The 12 backup words. Never log or send them. */
  mnemonic(): Promise<string | null> {
    return this.#call((raw) => raw.mnemonic() ?? null);
  }

  /** The wallet's first address, hex. To be paid, hand out `createRequest()` instead. */
  address(): Promise<string> {
    return this.#call((raw) => raw.address());
  }

  /** A request for any amount on the wallet's first address: the same address every time. */
  staticRequest(): Promise<string> {
    return this.#call((raw) => raw.contact_card(0));
  }

  /** The wallet's identity, hex: the same for every copy of this wallet. */
  identity(): Promise<string> {
    return this.#call((raw) => raw.identity());
  }

  /**
   * A payment request on a fresh address: the text a payer needs, to show,
   * send or put in a QR code. Each request has its own unlinkable address,
   * so make one per payment you expect: {@link requestStatus} then says
   * whether that one was paid, and a received transfer's `counterparty` is
   * the address of the request it settled.
   */
  createRequest(options: { amount?: number | bigint; memo?: string } = {}): Promise<string> {
    const amount = options.amount === undefined ? undefined : payable(options.amount, "amount");
    return this.#call((raw) => raw.new_request(amount, options.memo));
  }

  /** What one of this wallet's own requests has received. */
  requestStatus(request: string): Promise<RequestStatus> {
    return this.#call((raw) => raw.request_status(requestText(request)));
  }

  /**
   * Pay one or several requests in one transaction. Resolves once the
   * payment is published (see {@link PayOptions.waitMs}); keep
   * {@link start} running so it is confirmed and delivered. Throws a
   * {@link PaymentError}.
   */
  async pay(recipients: Recipient | Recipient[], options: PayOptions = {}): Promise<Payment> {
    const list = Array.isArray(recipients) ? recipients : [recipients];
    let outcome: PaymentError["paymentOutcome"] = "not-made";
    try {
      const waitMs = waitTime(options.waitMs, 0);
      return await this.#call(async (raw) => {
        const items = list.map((r) => {
          const to = requestText(r.to);
          const parsed = this.#sdk.parseRequest(to);
          // Without an amount the module pays the request's own, which must be more than 0 too.
          if (r.amount === undefined && parsed.amount === 0) throw new TypeError("this request asks for 0 sats: pay it an amount of more than 0");
          return {
            to,
            amount: r.amount === undefined ? undefined : Number(payable(r.amount, "amount")),
            // A request naming no courier is handed over by the payer: `proof`.
            manual: !parsed.courier,
            disclosure: {
              tell: r.tell ?? null,
              attach: r.attachCard ?? ((raw.share_card() as boolean) && (raw.can_attach_card(to) as boolean)),
            },
            intent: r.intent ?? crypto.randomUUID(),
            require_unpaid: r.requireUnpaid === true,
            ...(r.listed ? { listed: r.listed } : {}),
          };
        });
        outcome = "unknown";
        const paid = await raw.pay(items, waitMs);
        // Read in the same turn: nothing, a close included, comes between
        // the payment and what the caller is told of it.
        let transfers: Transfer[] = [];
        try {
          const history: Transfer[] = raw.history();
          transfers = paid.ids.flatMap((id: number) => history.filter((t) => t.id === id));
        } catch {}
        return { ...paid, transfers };
      });
    } catch (e: any) {
      if (e && typeof e === "object" && !e.paymentOutcome) e.paymentOutcome = outcome;
      throw e;
    }
  }

  /**
   * A confirmed payment's proof as text, to hand to its recipient, who
   * passes it to {@link receive}. A payment whose request named no courier
   * is recorded as handed over; one that goes through a courier is left to
   * it.
   */
  proof(id: number): Promise<string> {
    return this.#call(async (raw) => {
      const payment = sats(id, "id");
      const proof: string = await raw.prepare_handoff(payment);
      const transfer = (raw.history() as Transfer[]).find((t) => t.id === id);
      if (transfer && !transfer.courier) await raw.mark_handoff_shared(payment);
      return proof;
    });
  }

  /** Whether `request` pays an address this wallet issued. Throws if it is not a request of this network. */
  owns(request: string): Promise<boolean> {
    const { address } = this.#sdk.parseRequest(request);
    return this.#call((raw) => this.#owned(raw, address));
  }

  /**
   * What `request` has received if it pays an address this wallet issued,
   * `null` if not: both read in one turn, so a call accepted before
   * {@link close} is answered whole.
   */
  ownRequestStatus(request: string): Promise<RequestStatus | null> {
    const text = requestText(request);
    const { address } = this.#sdk.parseRequest(text);
    return this.#call(async (raw) => (this.#owned(raw, address) ? ((await raw.request_status(text)) as RequestStatus) : null));
  }

  #owned(raw: Raw, address: string): boolean {
    // Addresses are only ever added: the list is read again for one not seen yet.
    if (!this.#addresses.has(address)) this.#addresses = new Set(raw.addresses() as string[]);
    return this.#addresses.has(address);
  }

  /**
   * Credit coins: from `proof`, the text a payer handed over, or without it
   * every new coin waiting at this wallet's courier. {@link start} does the
   * latter by itself.
   */
  receive(proof?: string): Promise<ReceiveResult> {
    return this.#call((raw) => this.#pull(raw, proof?.trim()));
  }

  /**
   * One round of the wallet's background work: publish and confirm this
   * wallet's payments, deliver their proofs, receive coins and update the
   * backup. A failed step is reported as a `sync_error` event and tried
   * again by the next round.
   */
  sync(): Promise<void> {
    if (this.#closed) return Promise.reject(closedError());
    // One round at a time: a second asked for meanwhile is the one under way.
    // A round the wallet's close stops ends without an error: its steps
    // already queued are finished, and the next is not taken.
    this.#syncing ??= this.#round()
      .catch((error) => {
        if (!this.#closed) throw error;
      })
      .finally(() => {
        this.#syncing = null;
      });
    return this.#syncing;
  }

  async #round(): Promise<void> {
    // `whilePending` names a step the module refuses while a payment awaits
    // its block: not an error then. Whether one does is read in the step's
    // own turn, since a transfer can be made between two steps of a round.
    const step = async <T>(name: string, fn: (raw: Raw) => T | Promise<T>, whilePending = false): Promise<T | undefined> => {
      let quiet = false;
      try {
        return await this.#call((raw) => {
          quiet = whilePending && (raw.ratchet_pending() as boolean);
          return fn(raw);
        });
      } catch (error) {
        // Closed: the round stops here, quietly.
        if (this.#closed) throw error;
        if (!quiet) this.#emit({ type: "sync_error", step: name, error });
        return undefined;
      }
    };
    const pending = () => this.#call((raw) => raw.ratchet_pending() as boolean);
    // A publisher that refused a transaction for want of durable storage is
    // not sent it again by itself, and the transaction is then only watched,
    // never replaced: the operator has to act. `steps.publish()` retries.
    const paused = async () => {
      if (this.#paused === null) return false;
      // Asked again once a minute: a wallet nobody watches would otherwise
      // wait for an operator for good, and every later transfer behind it.
      if (Date.now() - this.#pausedAt >= 60_000) this.#paused = null;
      if (this.#paused === null) return false;
      const still = await this.#call((raw) => raw.pending_nullifier() === this.#paused && !raw.holds_receipt());
      if (!still) this.#paused = null;
      return still;
    };
    const publish = async () => {
      if (await paused()) return;
      try {
        await this.#call((raw) => raw.publish());
      } catch (error: any) {
        if (this.#closed) throw error;
        if (error?.publisherCode === "PersistenceRequired") {
          this.#paused = await this.#call((raw) => raw.pending_nullifier() ?? null);
          this.#pausedAt = Date.now();
        }
        this.#emit({ type: "sync_error", step: "publish", error });
      }
    };
    // Coins of a payment whose publishing failed before anything was signed.
    if (!(await pending()) && (await this.history()).some((t) => t.direction === "sent" && t.status === "pending")) {
      await publish();
    }
    if (await pending()) {
      // The publisher's answer was lost: the same transaction is sent again.
      if (!(await this.#call((raw) => raw.holds_receipt()))) await publish();
      const watch = await paused();
      // A confirmation that moved the account but could not save it: stop here.
      if ((await step("confirm", (raw) => raw.ratchet(watch))) === undefined && !(await pending())) return;
    }
    if (await pending()) await step("deliver", (raw) => raw.deliver_pending());
    await step("refresh", (raw) => raw.refresh_publications(), true);
    for (const t of await this.history()) {
      if (t.direction === "sent" && t.confirmation === "confirmed" && !t.proof_delivered && t.courier && !t.delivery_deferred) {
        await step("deliver", (raw) => raw.deliver(BigInt(t.id), { courier: t.courier }));
      }
    }
    // What a pull can change besides the balance, to say when it did.
    // Only to say when a list changed: a list that cannot be read (the module
    // refuses to hand over a number JavaScript cannot hold, as a request for
    // an absurd amount carries) must not keep the round from receiving.
    const mail = () =>
      this.#call((raw) =>
        JSON.stringify([
          raw.requests().map((r: IncomingRequest) => r.id),
          raw.introductions(),
          raw.contacts(),
          raw.sent_requests().map((r: SentRequest) => [r.hash, r.state]),
          raw.received_requests().map((r: ReceivedRequest) => [r.id, r.state]),
        ]),
      ).catch(() => null);
    const incoming = () => this.incoming().catch(() => [] as IncomingCoin[]);
    const before = await mail();
    const seen = new Set((await incoming()).map((coin) => coin.coin));
    await step(
      "receive",
      (raw) => {
        raw.set_collect_couriers(this.#collected(raw));
        return this.#pull(raw);
      },
      true,
    );
    for (const coin of await incoming()) if (!seen.has(coin.coin)) this.#emit({ type: "coin_incoming", coin });
    const after = await mail();
    if (before !== null && after !== null && after !== before) this.#emit({ type: "mail_arrived" });
    await step("backup", (raw) => raw.back_up());
  }

  /** Whether the publisher refused the pending transaction for want of durable storage; the sync asks again once a minute. */
  get publishPaused(): boolean {
    return this.#paused !== null;
  }

  /**
   * Run {@link sync} now and then every `intervalMs` (default 4000, from
   * 250 to 2147483647) after the last one finished.
   */
  start(options: { intervalMs?: number } = {}): void {
    const every = options.intervalMs ?? 4000;
    // Every round asks the network's services: no pause between rounds is a
    // flood, and a timer longer than it holds fires at once.
    if (!(every >= 250 && every <= MAX_TIMER_MS)) throw new TypeError(`the sync interval is at least 250 ms and at most ${MAX_TIMER_MS}`);
    if (this.#closed) throw closedError();
    if (this.#loop) return;
    // Named, so a loop stopped while its round ran does not go on beside a new one.
    const loop = (this.#loop = {});
    const tick = async () => {
      try {
        await this.sync();
      } catch (error) {
        if (!this.#closed) this.#emit({ type: "sync_error", step: "sync", error });
      }
      if (this.#loop === loop) this.#timer = setTimeout(tick, every);
    };
    void tick();
  }

  /** Stop the background sync. */
  stop(): void {
    this.#loop = null;
    if (this.#timer !== null) clearTimeout(this.#timer);
    this.#timer = null;
  }

  /**
   * Demo issuance: credit `amount` sats out of thin air and return the new
   * balance. The coins are unbacked; for development and test networks.
   */
  mint(amount: number | bigint): Promise<number> {
    const value = payable(amount, "amount");
    return this.#call(async (raw) => Number(await raw.mint(value)));
  }

  /** The whole wallet, seed included, as bytes for {@link Sdk.importKeyfile}. Keep it secret. */
  exportKeyfile(): Promise<Uint8Array> {
    return this.#call((raw) => raw.export_keyfile());
  }

  /** The block-explorer page of a transfer's Bitcoin transaction, once known. */
  explorerUrl(id: number): Promise<string | null> {
    return this.#call((raw) => raw.explorer_url(sats(id, "id")) ?? null);
  }

  /** The publisher's status: a cheap check that the network is reachable. */
  status(): Promise<PublisherStatus> {
    return this.#call((raw) => raw.status());
  }

  /**
   * Stop the sync and let go of the wallet, once the calls, gifts and gift
   * claims already made have finished; a sync round under way stops at its
   * next step. Every call made once `close` is called is refused at once.
   * The module's wallet is freed with it, keys and all: {@link raw} cannot
   * be used after.
   */
  close(): Promise<void> {
    this.#closed = true;
    this.#closing ??= (async () => {
      this.stop();
      // A claim publishes and saves the gift's keyfile outside the queue:
      // let go of before it ends, it would go on and report a failure.
      await Promise.allSettled([...this.#claims.values(), ...this.#outside]);
      // What that work, or a listener of its events, queued meanwhile too.
      for (let last; last !== this.#queue; ) await (last = this.#queue);
      const release = this.#release;
      // From here every call is refused before it touches the wallet (`#call`).
      this.#release = null;
      if (release) {
        // The module's service holds the listener, which holds this object:
        // without a free the wallet, its keys included, would stay in memory
        // for as long as the page or process runs. Freed before the lock is
        // let go of, so the next to open the wallet finds this one gone.
        try {
          this.#raw.free();
        } catch {}
      }
      await release?.();
      if (release) this.#emit({ type: "closed" });
    })();
    return this.#closing;
  }
}
