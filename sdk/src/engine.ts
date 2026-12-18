/**
 * The engine behind `ShieldedWallet` (`./index.ts`): loading the wallet
 * module, and the queue, lock, background sync, contacts, couriers, gifts,
 * withdrawals, Lightning payments and single steps over it. Not the
 * package's public face.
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

/**
 * Where the SDK keeps, in the wallet's storage beside the keyfile, what a
 * reload must not lose: the withdrawal tokens a post earned, and the intents
 * of Lightning payments the payout service has not settled ({@link Kept}). One
 * key for each wallet of the storage, by its name: a record written by one
 * wallet replaces what its key held.
 */
const keptKey = (name: string | undefined) => (name === undefined ? "shielded_csv_wallet_sdk" : `shielded_csv_wallet_sdk_${name}`);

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
  morps_key?: string;
  marker?: string;
  nonce?: string;
  explorer?: string;
  /**
   * The network's bridge: where withdrawals to Bitcoin are claimed, and what
   * names the Lightning payout service. Without it neither is offered.
   */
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
  /** For the payment of a withdrawal: the Bitcoin address paid and where its claim stands, as last recorded. */
  withdrawal: { address: string | null; reason: string | null; state: keyof typeof WITHDRAWAL_STATUS } | null;
  /** For a payment to the Lightning payout service: the Lightning payment it is. */
  lightning: LightningView | null;
  [key: string]: unknown;
}

const WITHDRAWAL_STATUS = {
  unclaimed: "UNCLAIMED",
  acknowledged: "ACKNOWLEDGED",
  payout_recorded: "PAYOUT_RECORDED",
  expired: "EXPIRED",
  rejected: "REJECTED",
} as const;

/** A withdrawal to a Bitcoin address, as the wallet last recorded it. */
export interface Withdrawal {
  /** The id of the transfer that paid it. */
  id: string;
  /** The Bitcoin address paid, where its script has one. */
  onchainAddress: string | undefined;
  /** What left the wallet, in sats. The address receives it less the bridge's network fee. */
  amountSats: number;
  /**
   * `UNCLAIMED`: the coin is spent and the bridge does not hold its claim;
   * the sync sends it until it does. `ACKNOWLEDGED`: the bridge holds the
   * claim and pays once the withdrawal's block has its confirmations.
   * `PAYOUT_RECORDED`: the bridge says it recorded the payout. That is the
   * bridge's word, checked against this withdrawal's address and amount: the
   * wallet does not look at Bitcoin. `EXPIRED`, `REJECTED`: the bridge gave
   * the claim up; the sync makes it again, every five minutes.
   */
  status: (typeof WITHDRAWAL_STATUS)[keyof typeof WITHDRAWAL_STATUS];
  /** Why the bridge rejected the claim. */
  reason: string | undefined;
  /**
   * The bridge refused the claim for its token, and a
   * {@link Withdrawals.check} found no kept token to offer instead, or the
   * one it offered was refused too: {@link Withdrawals.unlock} with this
   * withdrawal's id claims it at once with a token the post gave, and this
   * clears once its bridge says it holds the claim. A check runs when the wallet is opened,
   * so this holds from the first read; one that cannot read the
   * withdrawal's gate, or gets no answer from its bridge, leaves it as it
   * was.
   */
  needsUnlock: boolean;
  createdTime: Date | undefined;
}

/** What the network's bridge pays to Bitcoin addresses. Its own, unsigned word. */
export interface WithdrawalStatus {
  /** The least and, where the bridge has one, the most one withdrawal pays, in sats. */
  minSats: number;
  maxSats: number | undefined;
  /** The address types paid, as {@link WithdrawalFeeQuote.addressType} names them: `p2wpkh`, `p2tr`, ... */
  addressTypes: string[];
  /**
   * By address type, the network fee in sats the bridge takes from the
   * amount when one input covers the payout (one needing more pays more).
   * Empty when the bridge does not say.
   */
  feesSats: Record<string, number>;
  /** The confirmations a withdrawal's block needs before the bridge pays. */
  confirmations: number;
  /** The bridge's post gate, when a new withdrawal needs a token. */
  gate: WithdrawalGate | undefined;
}

/**
 * A bridge's post gate: it takes a new withdrawal only with a token, and a
 * public post on X earns a batch of them ({@link Withdrawals.unlock}). The
 * bridge enforces it, so no wallet can skip it. It is there for the
 * operator's publicity and protects nothing: a token has no value, it lets a
 * coin the wallet already holds be claimed.
 */
export interface WithdrawalGate {
  /** The word this wallet's post must contain: derived from its seed, the same after a restore. */
  postCode: string;
  /** What the post must contain besides, compared without case. */
  requiredWords: string[];
  /**
   * A post with both, as the wallet app writes it. It can say anything else,
   * but should name no amount: a public post that does can be matched to a
   * payout of that size.
   */
  postText: string;
  /** The withdrawals one post earns. One account earns one batch. */
  tokensPerPost: number;
  /** The withdrawals the tokens kept here still allow; with 0 a post comes first. */
  tokensLeft: number;
  /** The post already claimed here for this gate: its tokens can be had again from it. */
  post: string | undefined;
}

export interface WithdrawalFeeQuote {
  /** The address's type: `p2wpkh`, `p2tr`, ... */
  addressType: string;
  /**
   * About what the bridge takes from the amount as the network fee, in sats:
   * its figure for a payout one input covers, so the real one can be higher.
   * Undefined when the bridge names none for this type of address.
   */
  feeSats: number | undefined;
  /** About what the address receives: the amount less `feeSats`. */
  receivedSats: number | undefined;
}

/**
 * What a failed {@link Withdrawals.unlock} throws. `unlockCode` says what
 * this SDK can tell without reading words: `not_a_post`, the link is not the
 * address of a post on X (nothing was asked); `no_gate`, the bridge asks for
 * no post; `not_issued`, the bridge gave no tokens, `message` being its
 * reason to show: no such post, a post without the code or the required
 * words, an account whose tokens went to another wallet, too many lookups,
 * or X or the bridge out of reach. The wallet module passes those on as
 * text alone, so they cannot be told apart here.
 */
export interface UnlockError extends Error {
  unlockCode: "not_a_post" | "no_gate" | "not_issued";
}

// A Lightning payment as the module lists it.
interface LightningView {
  payout: string;
  intent: string | null;
  to: string;
  kind: "address" | "invoice";
  amount: number;
  payment: number | null;
  state: "recorded" | "sending" | "paid" | "refunding" | "refunded" | "lost" | "kept";
  reason: string | null;
  invoice: string | null;
  preimage: string | null;
  fee_msat: number | null;
}

/** A Lightning payment made through the network's payout service. */
export interface LightningPayment {
  /** Its id at the payout service. */
  id: string;
  /** The invoice or the Lightning address paid. */
  destination: string;
  kind: "INVOICE" | "ADDRESS";
  /** What the payee receives, in sats. */
  amountSats: number;
  /**
   * `RECORDED`: noted in the wallet; its transfer to the service is not
   * made, or was cut short while it was made (`transferId` then names it)
   * and is finished by the sync. `SENDING`: transferred to the service,
   * which is paying it. `PAID`: paid; `paymentPreimage` is the evidence.
   * `REFUNDING`: Lightning failed and the coins are coming back. `REFUNDED`:
   * they were sent back, and arrive as an incoming transfer. `LOST`: the
   * service says the transfer never landed, so nothing is paid so far;
   * should it land after all, the service pays it or sends it back. `KEPT`:
   * the service holds the coins and cannot return them (`reason`); its
   * operator may settle it. Neither of the last two is final, and neither
   * is a reason to pay again.
   */
  status: "RECORDED" | "SENDING" | "PAID" | "REFUNDING" | "REFUNDED" | "LOST" | "KEPT";
  /** Why the last attempt failed, the coins come back, or are kept. */
  reason: string | undefined;
  /** The transfer to the payout service that pays for it, once made. */
  transferId: string | undefined;
  /** Once paid: the invoice paid, its preimage (hex) and the routing fee in millisats. */
  encodedInvoice: string | undefined;
  paymentPreimage: string | undefined;
  feeMsat: number | undefined;
  /** The intent it was made under. */
  intent: string | undefined;
}

/** What the network's Lightning payout service pays. */
export interface LightningTerms {
  /** The Bitcoin network it pays Lightning on: `bitcoin`, `signet` or `regtest`. */
  network: string;
  /** The least and the most one payment's payee receives, in sats. */
  minSats: number;
  maxSats: number;
  /** The largest routing fee cap (`maxFeeSats`) it takes. */
  feeLimitSats: number;
  /** How long a failing payment is retried before the coins come back. */
  retrySecs: number;
  /** Why it pays nothing out now, when it is paused. */
  paused: string | undefined;
}

/** A BOLT11 invoice as it reads. */
export interface LightningInvoice {
  /** The invoice in its canonical spelling. */
  encodedInvoice: string;
  paymentHash: string;
  expiresAt: Date;
  /** The amount it names, if it names one. */
  amountSats: number | undefined;
}

/** What a Lightning address takes, as its service told the payout service. */
export interface LightningAddress {
  /** The address as asked, lower case. */
  address: string;
  /** The least and the most it takes, in whole sats; `minSats > maxSats` when it takes none. */
  minSats: number;
  maxSats: number;
  /** Its description of itself, to show the payer. */
  description: string;
  /** Its payment details: pass them to {@link Lightning.payAddress}, which pays only under them. */
  metadata: string;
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
 * What a failed `pay`, withdrawal or Lightning payment throws.
 * `paymentOutcome` says what happened to the money: `not-made` may be tried
 * again; `made` and `unknown` must not be paid again under a new intent.
 */
export interface PaymentError extends Error {
  paymentOutcome: "made" | "not-made" | "unknown";
  /** A withdrawal that failed with its coin made names its transfer: the sync finishes it, and it must not be made again. */
  withdrawalId?: number;
  /** The address was withdrawn to before, and `reuseAddress` was not given. Nothing was spent. */
  scriptReused?: boolean;
  /**
   * The bridge's post gate needs a token and no unspent one is kept: none
   * was, or the bridge refused every one left as spent or not its own.
   * {@link Withdrawals.unlock} first. Nothing was spent.
   */
  noTokens?: boolean;
  /**
   * A Lightning payment to this destination (of this amount, for an
   * address) was asked before without an intent and its outcome never
   * heard, under another amount than now, or, where it made nothing, another
   * fee or other address details, or this call names an intent of its own. Nothing was made: look at {@link Lightning.list} first; then
   * asking under this intent answers or makes that payment, and
   * {@link Lightning.forgetAttempt} with it starts a separate one.
   */
  earlierIntent?: string;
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

/**
 * Withdrawals to Bitcoin addresses through the network's bridge, besides
 * {@link Wallet.withdraw}. A withdrawal is a coin spent to the bridge and a
 * claim the bridge must hold to pay it: the background sync sends the claim
 * until the bridge has it and asks where it stands, as {@link check} does.
 */
export interface Withdrawals {
  /** What the bridge pays and whether it has a post gate; undefined where the network names no bridge. */
  getStatus(): Promise<WithdrawalStatus | undefined>;
  /** Whether `text` is a Bitcoin address of the network's chain. */
  isAddress(text: string): Promise<boolean>;
  /** Whether this wallet already withdrew to `address`: say so before asking for the reuse ({@link Wallet.withdraw}). */
  addressUsed(address: string): Promise<boolean>;
  /**
   * Earn the gate's tokens with the link to a post on X that carries
   * {@link WithdrawalGate.postCode} and its required words. The bridge is
   * shown the post and a secret only this wallet's seed gives, not where a
   * withdrawal will go, and the tokens are kept in the wallet's storage. The
   * same post gives the same tokens again, as after a restore. With
   * `withdrawalId`, a withdrawal that {@link Withdrawal.needsUnlock}, the
   * post is claimed at the bridge that one was made for, and the call
   * resolves after that withdrawal's claim was made again with one of the
   * tokens, if it still waits for one; `tokensLeft` counts what is left
   * after it. Other withdrawals waiting are given theirs by the next round
   * of the sync ({@link check}), and a bridge that cannot be asked leaves
   * the named one to it too. Throws an {@link UnlockError}.
   */
  unlock(post: string, options?: { withdrawalId?: string }): Promise<{ tokensLeft: number }>;
  /** The gate of the bridge a withdrawal was made for, whose tokens finish it when it {@link Withdrawal.needsUnlock}. */
  getGate(withdrawalId: string): Promise<WithdrawalGate | undefined>;
  /** Every withdrawal as last recorded, newest first, without asking the bridge. */
  list(): Promise<Withdrawal[]>;
  get(id: string): Promise<Withdrawal | undefined>;
  /**
   * Ask the bridge where every withdrawal stands and send it the claims it
   * does not hold, one refused for its token with the next kept token: one
   * token a check for each withdrawal, so a bridge that refuses whatever it
   * is offered does not use them all up at once. The background sync does
   * so by itself: every 20 s while a withdrawal is unclaimed or
   * acknowledged, every 5 minutes for an expired or rejected one. Returns
   * every withdrawal.
   */
  check(): Promise<Withdrawal[]>;
}

/**
 * Lightning payments through the network's payout service, besides
 * {@link Wallet.payLightning}. A payment is a transfer to the service with
 * the payout's instructions sealed in it; the service pays Lightning within
 * seconds of holding it, or sends the coins back once Lightning has kept
 * failing. The service holds the coins in between and is trusted with them.
 */
export interface Lightning {
  getTerms(): Promise<LightningTerms>;
  /**
   * Read a BOLT11 invoice: its signature is checked, and that it has two
   * minutes left. Whether it is of the network the service pays on is
   * checked when it is paid, before anything is spent.
   */
  parseInvoice(invoice: string): Promise<LightningInvoice>;
  /** What a Lightning address (`name@domain`) takes, asked through the payout service. */
  lookupAddress(address: string): Promise<LightningAddress>;
  /** Every Lightning payment as last recorded, newest first, without asking the service. */
  list(): Promise<LightningPayment[]>;
  get(id: string): Promise<LightningPayment | undefined>;
  /**
   * Ask the payout service where the open payments stand. The background
   * sync does so by itself every 15 s while one is open, without waiting
   * for the answers. One check is asked at a time: a call while one is in
   * flight is answered with it. Returns every payment.
   */
  check(): Promise<LightningPayment[]>;
  /**
   * Give up an earlier attempt ({@link PaymentError.earlierIntent}), so
   * that the same payment is asked anew. One that made no payment is
   * cancelled. One made and not yet paid or refunded (lost or kept, say)
   * is not touched and may still pay: only the wallet's memory of it goes,
   * which is how a caller pays the same address and amount again on
   * purpose. Refused for a payment that cannot be told made or not (an
   * interrupted one): look at the transfers first.
   */
  forgetAttempt(intent: string): Promise<void>;
}

export type WalletEvent =
  | { type: "balance_update"; balance: number }
  /** A withdrawal's status, or whether it needs a post, changed. */
  | { type: "withdrawal_updated"; withdrawal: Withdrawal }
  /** A Lightning payment's status or reason changed. */
  | { type: "lightning_updated"; payment: LightningPayment }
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
  "usable_bridge_status",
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
  "bridge_status", "withdrawal_tokens", "withdraw", "withdrawals", "withdrawal_states", "withdrawal_address_used",
  "withdrawal_token_used", "retry_withdrawal_claim", "is_l1_address", "l1_address_type",
  "parse_lightning_invoice", "lightning_terms", "lightning_address", "pay_lightning", "cancel_unpaid_lightning",
  "lightning_payments", "lightning_statuses", "apply_lightning_statuses",
];

// A bridge's post gate as its status describes it: what the module's token calls take.
interface Gate {
  issuer: string;
  epoch: string;
  key: string;
  tokens: number;
  require: string[];
}

/**
 * What {@link keptKey} holds, for the wallet `owner` (its identity) alone:
 * a record of another wallet reads as none, and is written over.
 *
 * `gates`: the tokens a post earned at each bridge's gate, in hex. `spent`
 * are those used; `reserved`, those of them taken for a withdrawal whose
 * outcome was not written back here (the page or process ended meanwhile),
 * which the wallet's own record of the tokens its withdrawals were given
 * then settles. A token the bridge refused is spent too: the wallet reads
 * only the bridge's own refusal of a token as one. They are kept here and not in the keyfile because the post gives the
 * same tokens again: the wallet app does the same. A gate's record whose
 * tokens are all spent is cut down, when another gate is unlocked, to those
 * the bridge refused, which the wallet's own record cannot show spent.
 *
 * `pending`: for each Lightning payment asked without an intent, digests of
 * what it pays (`key`) and under which fee and details (`details`), and
 * the intent it was asked under, so that asking again before its outcome
 * reached the caller is answered with that payment and pays nothing twice.
 * `heard` marks one whose outcome reached the caller, written once the
 * caller has had a turn with it (`#heard`), `at` when it was
 * asked, `settled` when the sync first found its payment settled. It goes
 * once the service has settled the payment and its outcome was heard, or
 * a day after it settled if it never was, or a day after it was asked if
 * no payment was made under it (`#retireSettled`), or at once if the
 * attempt is known to have made nothing. A newer entry of the same terms is
 * made only once the older one's outcome reached the caller, so the older
 * one is then marked `superseded` and answers nothing again, even once the
 * newer one is gone (settled, or let go with `forgetAttempt`); it stays
 * only until it is retired as any entry is. Entries kept before the mark are
 * marked when read: all but the newest of each key are superseded.
 */
interface Kept {
  owner: string;
  gates: {
    issuer: string;
    epoch: string;
    key: string;
    post: string;
    tokens: string[];
    spent: string[];
    reserved: string[];
  }[];
  pending: { key: string; details: string; intent: string; superseded?: true; heard?: true; at?: number; settled?: number }[];
}

const OUTCOMES = ["made", "not-made", "unknown"];

// The address of a post on X, as the bridge reads one.
const POST_ADDRESS = /^https:\/\/(?:www\.|mobile\.)?(?:x|twitter)\.com\/[A-Za-z0-9_]{1,15}\/status\/\d{1,20}(?:[/?#].*)?$/;

// A Lightning address (LUD-16), with or without `lightning:`.
const LIGHTNING_ADDRESS = /^(?:lightning:)?([a-z0-9\-_.+]+)@((?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63})$/i;

// Lightning payments the payout service may still say something new of.
const OPEN_LIGHTNING = ["recorded", "sending", "refunding", "lost", "kept"];
// The final states of a payment made: those a payment asked without an
// intent is forgotten in (`#retireSettled`). Lost and kept are not: a lost
// coin may land after all, and a kept one still holds the debit.
const SETTLED_LIGHTNING = ["paid", "refunded"];

// How long a Lightning payment whose outcome the caller never heard stays
// remembered once settled, for a retry to be answered with it; and one
// under which no payment was made, from when it was asked.
const UNHEARD_MS = 24 * 3600_000;

// The most of a bridge's status the module reads; a longer one it refuses.
const MAX_BRIDGE_STATUS_BYTES = 64 * 1024;

// The most of a fee quote, or of the payout service's reason for refusing one, that is read.
const MAX_FEE_QUOTE_BYTES = 4 * 1024;

// How long a token whose withdrawal ended without an outcome stays reserved
// while the wallet does not record it: the module had finished with it when
// the call returned, so this is only a margin.
const IN_DOUBT_MS = 10 * 60_000;

function keptGate(kept: Kept, gate: Pick<Gate, "issuer" | "epoch" | "key">) {
  return kept.gates.find((g) => g.issuer === gate.issuer && g.epoch === gate.epoch && g.key === gate.key);
}

// A withdrawal's id, which is its transfer's, as the module takes it.
function paymentId(id: string): bigint {
  if (!/^(0|[1-9]\d*)$/.test(id)) throw new TypeError(`"${id}" is not a withdrawal's id`);
  return BigInt(id);
}

function lightningAddress(text: string): string | null {
  const match = LIGHTNING_ADDRESS.exec(text.trim());
  return match ? `${match[1]}@${match[2]}`.toLowerCase() : null;
}

function toLightningPayment(p: LightningView): LightningPayment {
  return {
    id: p.payout,
    destination: p.to,
    kind: p.kind === "address" ? "ADDRESS" : "INVOICE",
    amountSats: p.amount,
    status: p.state.toUpperCase() as LightningPayment["status"],
    reason: p.reason ?? undefined,
    transferId: p.payment == null ? undefined : String(p.payment),
    encodedInvoice: p.invoice ?? undefined,
    paymentPreimage: p.preimage ?? undefined,
    feeMsat: p.fee_msat ?? undefined,
    intent: p.intent ?? undefined,
  };
}

/** The Lightning payment a transfer to the payout service pays for. */
export function lightningOf(t: Transfer): LightningPayment | undefined {
  return t.lightning ? toLightningPayment(t.lightning) : undefined;
}

async function digest(value: unknown): Promise<string> {
  const hash = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(JSON.stringify(value)));
  return Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function sentIds(raw: Raw): Set<number> | null {
  try {
    return new Set((raw.history() as Transfer[]).filter((t) => t.direction === "sent").map((t) => t.id));
  } catch {
    return null;
  }
}

// What a failed Lightning payment made. The module's own word stands where
// it gives one. Otherwise it names the coins a payment left behind
// (`paymentIds`); it cannot be told when the module asks for a review (an
// earlier payment was interrupted, or storage could not confirm this one);
// else a sent transfer new to the history, read in the same turn, says it
// was made, and an unchanged history that it was not.
function lightningOutcome(error: any, before: Set<number> | null, after: Set<number> | null): PaymentError["paymentOutcome"] {
  if (OUTCOMES.includes(error?.paymentOutcome)) return error.paymentOutcome;
  if (Array.isArray(error?.paymentIds) && error.paymentIds.length) return "made";
  if (error?.reviewPayment || !before || !after) return "unknown";
  if ([...after].some((id) => !before.has(id))) return "made";
  return before.size === after.size ? "not-made" : "unknown";
}

function withOutcome(e: any, outcome: PaymentError["paymentOutcome"]): any {
  const error = e !== null && typeof e === "object" ? e : new Error(String(e));
  if (!error.paymentOutcome) error.paymentOutcome = outcome;
  return error;
}

// A response's body as text, or null if it is longer than `limit` bytes:
// read from its stream, so a long one is never held whole.
async function boundedText(response: Response, limit: number): Promise<string | null> {
  const reader = response.body?.getReader();
  if (!reader) throw new Error("the response's body cannot be read within a bound");
  const chunks: Uint8Array[] = [];
  let length = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    length += value.byteLength;
    if (length > limit) {
      reader.cancel().catch(() => {});
      return null;
    }
    chunks.push(value);
  }
  const bytes = new Uint8Array(length);
  let at = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, at);
    at += chunk.byteLength;
  }
  return new TextDecoder().decode(bytes);
}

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

// WASM verifies the family when opening a wallet. Reinstalling its public
// directory for every SDK call would discard its cached prover.
const loadedFamily = new WeakMap<object, string>();

export async function loadMorps(wallet: Raw, network: NetworkConfig, read: () => Promise<Uint8Array>): Promise<void> {
  const family = network.morps_key;
  if (family == null || loadedFamily.get(wallet) === family) return;
  if (!/^[a-f0-9]{64}$/i.test(family) || typeof wallet.set_morps_keys !== "function") {
    throw new Error("the network requires a MORPS family and a compatible wallet module");
  }
  wallet.set_morps_keys(await read());
  loadedFamily.set(wallet, family);
}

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
    throw new Error(
      `the wallet module at ${source.href} lacks calls this SDK makes (${missing.join(", ")}): it is a build older than this SDK, or one this SDK is too old for`,
    );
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
  await loadMorps(GlassWallet, network, () => fetched(new URL("morps-keys.bin", source)));
  const walletUrl = options.walletUrl ?? new URL("..", source).href;
  const storage = options.storage ?? globalThis.localStorage;
  return new Sdk(GlassWallet, { ...network, backup: network.backup ?? network.courier }, walletUrl, storage, options.name, local(options));
}

/** The loaded wallet module: make, open or restore one wallet of the storage, the one `name` names. */
export class Sdk {
  readonly #module: Raw;
  /** The network this SDK talks to. */
  readonly network: NetworkConfig;
  /** Which wallet of the storage; `undefined` for the unnamed one. */
  readonly name: string | undefined;

  readonly #walletUrl: string;
  /** @internal The storage the wallet's keyfile is in. */
  readonly storage: WalletStorage;

  /** @internal Use {@link connect}. */
  constructor(module: unknown, network: NetworkConfig, walletUrl: string, storage: WalletStorage, name?: string, local = false) {
    this.#module = module;
    this.network = network;
    this.#walletUrl = walletUrl;
    this.storage = storage;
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
      await storeLocked(() => {
        this.#module.clear_keyfile(this.name);
        this.storage.removeItem(keptKey(this.name));
      });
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
  // The withdrawals whose claim a check found refused for its token, with no
  // kept token left to try, until a check or an unlock says otherwise.
  #needTokens = new Set<string>();
  // Tokens taken here whose withdrawal ended without the wallet saying what it made, and since when (ms).
  #inDoubt = new Map<string, number>();
  // When the bridges, and the payout service, were last asked (ms); 0: ask with the next sync round.
  #withdrawalsChecked = 0;
  #lightningChecked = 0;
  // The Lightning status batch in flight (`#checkLightning`).
  #lightningRun: Promise<LightningPayment[]> | null = null;
  // The intents of Lightning payments whose outcome was given to the caller
  // in this session, as their entries' `heard` says in storage: this set
  // stands in for a mark that could not be written.
  #answered = new Set<string>();
  // Of those, the ones whose outcome is still on its way to the caller: the
  // call that gives it has returned, but not yet its caller's turn. Their
  // entries are neither marked heard nor retired until it is (`#heard`).
  #undelivered = new Set<string>();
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

  /** Withdrawals to Bitcoin addresses; see {@link Withdrawals}. */
  readonly withdrawals: Withdrawals = {
    getStatus: async () => {
      if (!this.#sdk.network.withdraw) return undefined;
      return this.#call(async (raw) => {
        const status = await raw.bridge_status(undefined);
        return {
          minSats: status.min_value,
          maxSats: status.max_value ?? undefined,
          addressTypes: status.scripts,
          feesSats: status.fees,
          confirmations: status.depth,
          gate: this.#gate(raw, status),
        };
      });
    },
    isAddress: (text) => this.#call((raw) => raw.is_l1_address(text)),
    addressUsed: (address) => this.#call((raw) => raw.withdrawal_address_used(address)),
    unlock: async (post, options = {}) => {
      // Read once, as the call is made: the post is redeemed at this
      // withdrawal's bridge and its token given to this withdrawal, whatever
      // the caller does with `options` meanwhile.
      const withdrawalId = options.withdrawalId;
      const unlocked = await this.#call(async (raw) => {
        const refused = (unlockCode: UnlockError["unlockCode"], error: any) =>
          Object.assign(error !== null && typeof error === "object" ? error : new Error(String(error)), { unlockCode });
        const link = post.trim();
        if (!POST_ADDRESS.test(link)) throw refused("not_a_post", new TypeError("this is not the link to a post on X"));
        const payment = withdrawalId === undefined ? undefined : paymentId(withdrawalId);
        // Read first: a record that cannot be read is not written over, and the post is not looked up for nothing.
        const kept = this.#kept(raw);
        let gate: Gate | null;
        let tokens: string[] = [];
        try {
          gate = (await raw.bridge_status(payment)).gate;
          if (gate) tokens = await raw.withdrawal_tokens(gate, link, payment);
        } catch (e) {
          throw refused("not_issued", e);
        }
        if (!gate) throw refused("no_gate", new Error("this bridge asks for no post"));
        const had = keptGate(kept, gate);
        // The same post gives the same tokens, so what is known of them stays,
        // and a token the wallet used is found spent by its record. A gate may issue another batch size within
        // its epoch. Another gate's record stays while it has a token to give
        // or one in doubt: a withdrawal waiting at an earlier bridge is
        // finished with those. Once it has neither, it is cut down to the
        // spent tokens the wallet's own record does not show used, those the
        // bridge refused: claiming that gate's post again gives them back,
        // and only this keeps them spent, so they are not offered to the
        // bridge again. It goes once there are none; at most one such record
        // of at most a post's tokens is kept for each gate.
        kept.gates = kept.gates.flatMap((g) => {
          if (g === had) return [];
          if (g.reserved.length || g.tokens.some((t) => !g.spent.includes(t))) return [g];
          const refused = g.spent.filter((t) => !raw.withdrawal_token_used(t));
          return refused.length ? [{ ...g, tokens: refused, spent: refused, reserved: [] }] : [];
        });
        kept.gates.push({
          issuer: gate.issuer,
          epoch: gate.epoch,
          key: gate.key,
          post: link,
          tokens: [...new Set([...tokens, ...(had?.tokens ?? [])])],
          spent: had?.spent ?? [],
          reserved: had?.reserved ?? [],
        });
        this.#keep(kept);
        // For the withdrawal named, if it waits for a token, its claim is
        // made now with one, and `needsUnlock` changes on the bridge's answer
        // to it, as in a round: the token goes to it, not to another waiting
        // at the same gate. This is done in the turn that stored the tokens,
        // so a check or sync round queued meanwhile cannot give the token
        // away first, nor offer this withdrawal another. A bridge that cannot
        // be asked leaves it to the next round. The count is read after, as
        // that claim may have taken a token.
        let changed: Withdrawal | undefined;
        if (withdrawalId !== undefined) changed = await this.#claimWithToken(raw, withdrawalId, gate).catch(() => undefined);
        // A claim that waits for a token is made with the next sync round,
        // due at once.
        this.#withdrawalsChecked = 0;
        return { changed, tokensLeft: this.#settleTokens(raw, gate) };
      });
      if (unlocked.changed) this.#emit({ type: "withdrawal_updated", withdrawal: unlocked.changed });
      return { tokensLeft: unlocked.tokensLeft };
    },
    getGate: (withdrawalId) => this.#call(async (raw) => this.#gate(raw, await raw.bridge_status(paymentId(withdrawalId)))),
    list: () => this.#call((raw) => this.#withdrawalsOf(raw)),
    get: async (id) => (await this.withdrawals.list()).find((w) => w.id === id),
    check: () => this.#checkWithdrawals(),
  };

  /** Lightning payments through the payout service; see {@link Lightning}. */
  readonly lightning: Lightning = {
    getTerms: async () => {
      const terms = await this.#lookup((raw) => raw.lightning_terms());
      return {
        network: terms.network,
        minSats: terms.min_sats,
        maxSats: terms.max_sats,
        feeLimitSats: terms.fee_limit_sats,
        retrySecs: terms.retry_secs,
        paused: terms.paused ?? undefined,
      };
    },
    parseInvoice: (invoice) => this.#call((raw) => this.#invoice(raw, invoice)),
    lookupAddress: async (address) => {
      const asked = lightningAddress(address);
      if (!asked) throw new TypeError(`"${address}" is not a Lightning address`);
      const payee = await this.#lookup((raw) => raw.lightning_address(asked));
      // The address shown and paid is the one asked for, never one an answer names.
      if (String(payee?.address ?? "").toLowerCase() !== asked) {
        throw new Error("the Lightning payout service answered for another address");
      }
      // The limits are decimal strings of millisats, exact beyond what a number holds.
      const whole = (msat: string, up: boolean) => {
        const sats = (BigInt(msat) + (up ? 999n : 0n)) / 1000n;
        return sats > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(sats);
      };
      let description = "";
      try {
        description = String(JSON.parse(payee.metadata).find((entry: any) => entry?.[0] === "text/plain")?.[1] ?? "");
      } catch {}
      return {
        address: asked,
        minSats: whole(payee.min_msat, true),
        maxSats: whole(payee.max_msat, false),
        description,
        metadata: payee.metadata,
      };
    },
    list: () =>
      this.#call(async (raw) => ((await raw.lightning_payments(false)) as LightningView[]).map(toLightningPayment).reverse()),
    get: async (id) => (await this.lightning.list()).find((p) => p.id === id),
    check: () => this.#checkLightning(),
    forgetAttempt: (intent) =>
      this.#call(async (raw) => {
        // A payment made stands, and the module refuses to cancel it: only
        // the intent kept here goes. One not made is cancelled first.
        const record = ((await raw.lightning_payments(false)) as LightningView[]).find((p) => p.intent === intent);
        if (record?.payment == null) await raw.cancel_unpaid_lightning(intent);
        const kept = this.#kept(raw);
        kept.pending = kept.pending.filter((p) => p.intent !== intent);
        this.#keep(kept);
        this.#answered.delete(intent);
      }),
  };

  // What the SDK keeps for this wallet beside its keyfile. Read and written
  // in the wallet's turn alone. A record that cannot be read is refused, not
  // read as none: the next write would replace it, and with it the tokens
  // and the Lightning payments it keeps from being paid twice.
  #kept(raw: Raw): Kept {
    const owner: string = raw.identity();
    const key = keptKey(this.#sdk.name);
    const stored = this.#sdk.storage.getItem(key);
    if (stored == null) return { owner, gates: [], pending: [] };
    let kept: any;
    try {
      kept = JSON.parse(stored);
    } catch {}
    // Another wallet's, as after a restore or an import under this name with `replace`: it went with that wallet.
    if (typeof kept?.owner === "string" && kept.owner !== owner) return { owner, gates: [], pending: [] };
    const lists = (g: any) => Array.isArray(g?.tokens) && Array.isArray(g.spent) && Array.isArray(g.reserved);
    if (kept?.owner !== owner || !Array.isArray(kept.gates) || !kept.gates.every(lists) || !Array.isArray(kept.pending)) {
      throw new Error(
        `the withdrawal tokens and Lightning payments kept for this wallet (storage key "${key}") cannot be read, and are left as they are: repair that entry, or remove it to go on without them`,
      );
    }
    // Kept when a refused token was set apart, since a refusal then could
    // have another cause: it is offered again, and is spent if refused now.
    for (const g of kept.gates) delete g.refused;
    // Kept before older entries were marked superseded: only the newest of each key answers.
    const newest = new Set<string>();
    for (let i = kept.pending.length - 1; i >= 0; i--) {
      const p = kept.pending[i];
      if (newest.has(p.key)) p.superseded = true;
      else newest.add(p.key);
    }
    return kept;
  }

  #keep(kept: Kept): void {
    this.#sdk.storage.setItem(keptKey(this.#sdk.name), JSON.stringify(kept));
  }

  // Bring the tokens kept for `gate` in line with the wallet's own record of
  // the tokens its withdrawals were given, which a restore brings back. One
  // the wallet used is used here. One still reserved that the
  // wallet knows nothing of was taken for a withdrawal that made no coin, and
  // is unused again: this runs in the wallet's turn, where no withdrawal of
  // this page is under way, and no other page or process has the wallet
  // open. One whose withdrawal ended here without an outcome stays reserved
  // while the wallet does not record it, for IN_DOUBT_MS, and is then unused
  // again too. Returns how many are left to offer.
  #settleTokens(raw: Raw, gate: Pick<Gate, "issuer" | "epoch" | "key">): number {
    const kept = this.#kept(raw);
    const record = keptGate(kept, gate);
    if (!record) return 0;
    const used = record.tokens.filter((token) => raw.withdrawal_token_used(token));
    for (const [token, since] of this.#inDoubt) {
      if (used.includes(token) || Date.now() - since >= IN_DOUBT_MS) this.#inDoubt.delete(token);
    }
    const reserved = record.reserved.filter((token) => this.#inDoubt.has(token));
    const spent = record.tokens.filter(
      (token) => used.includes(token) || reserved.includes(token) || (record.spent.includes(token) && !record.reserved.includes(token)),
    );
    if (reserved.length !== record.reserved.length || spent.length !== record.spent.length) {
      record.spent = spent;
      record.reserved = reserved;
      this.#keep(kept);
    }
    return record.tokens.length - spent.length;
  }

  // Settle every gate's tokens while one taken here is in doubt, so that it
  // is not held back for longer than the wallet's record leaves it in doubt.
  #settleInDoubt(raw: Raw): void {
    if (!this.#inDoubt.size) return;
    for (const gate of this.#kept(raw).gates) this.#settleTokens(raw, gate);
  }

  // Hand out the next unused token kept for `gate`, or null. It counts as
  // used from this moment, in storage, and is reserved until `#returnToken`
  // says what became of it: a page closed while its coin is being made does
  // not find the token unused on its next load and send a second coin out
  // with it.
  #takeToken(raw: Raw, gate: Gate): string | null {
    const kept = this.#kept(raw);
    const record = keptGate(kept, gate);
    const token = record?.tokens.find((t) => !record.spent.includes(t));
    if (!record || !token) return null;
    record.spent.push(token);
    record.reserved.push(token);
    this.#keep(kept);
    return token;
  }

  // What became of a token taken: `used`, it went with a withdrawal or the
  // bridge refused it; not `used`, it went nowhere and is unused again;
  // null, that cannot be said, and it stays reserved. The record is
  // bookkeeping, so a write that fails is passed over: the token then stays
  // reserved too, for `#settleTokens` to settle from the wallet's record.
  #returnToken(raw: Raw, gate: Gate, token: string, used: boolean | null): void {
    if (used === null) {
      this.#inDoubt.set(token, Date.now());
      return;
    }
    try {
      const kept = this.#kept(raw);
      const record = keptGate(kept, gate);
      if (!record) return;
      record.reserved = record.reserved.filter((t) => t !== token);
      if (!used) record.spent = record.spent.filter((t) => t !== token);
      this.#keep(kept);
    } catch {}
  }

  // A bridge's gate as `bridge_status` gave it, with what is kept here for it.
  #gate(raw: Raw, status: { gate: Gate | null; post_code: string | null }): WithdrawalGate | undefined {
    const gate = status.gate;
    if (!gate) return undefined;
    const tokensLeft = this.#settleTokens(raw, gate);
    // A test network is not called mainnet in a public post.
    const chain = this.#sdk.network.chain === "main" ? "mainnet" : "testnet";
    return {
      postCode: status.post_code ?? "",
      requiredWords: gate.require,
      postText: [`Unshielding to ${chain} from ${status.post_code}`, ...gate.require].join(" "),
      tokensPerPost: gate.tokens,
      tokensLeft,
      post: keptGate(this.#kept(raw), gate)?.post,
    };
  }

  /** The withdrawal a transfer paid for, if it paid one. */
  withdrawalOf(t: Transfer): Withdrawal | undefined {
    if (!t.withdrawal) return undefined;
    return {
      id: String(t.id),
      onchainAddress: t.withdrawal.address ?? undefined,
      amountSats: t.amount,
      status: WITHDRAWAL_STATUS[t.withdrawal.state],
      reason: t.withdrawal.reason ?? undefined,
      needsUnlock: this.#needTokens.has(String(t.id)),
      createdTime: t.timestamp == null ? undefined : new Date(t.timestamp * 1000),
    };
  }

  #withdrawalsOf(raw: Raw): Withdrawal[] {
    return (raw.history() as Transfer[]).flatMap((t) => this.withdrawalOf(t) ?? []);
  }

  // Ask the bridges about every withdrawal and make the claims they do not
  // hold, once, then hand a kept token to each claim its bridge refused for
  // its own, claiming that withdrawal alone again with it, so a round asks
  // the bridges after each withdrawal once however many wait. A token is of one bridge's gate, and a withdrawal's claim goes to
  // the bridge it was made for, so each is offered only tokens kept for that
  // bridge's gate, to that withdrawal alone; a bridge that cannot be asked
  // is passed over. The wallet keeps a token it gives a withdrawal with that
  // withdrawal whatever the bridge answers, so the token is taken before it
  // is offered and given back only if the wallet did not give it. A
  // withdrawal is offered one token a round: one the bridge refused is
  // passed over for the next in the next round, which is how a restored
  // wallet, its post claimed again, finds an unspent one.
  //
  // `needsUnlock` changes only on what a bridge said this round: set where
  // the claim was refused for its token and no kept token was left to
  // offer, or the token offered was refused too; cleared where the bridge
  // said it holds the claim (`held`: it acknowledged it, or found it held
  // when asked), asks for no token, or recorded the payout. A withdrawal
  // whose gate could not be read, or whose claim or poll got no answer,
  // keeps what the last round said: an acknowledgement kept from before is
  // no answer, since the module claims again one its bridge no longer
  // holds, and that claim can be refused for its token.
  //
  // `atOpen`: the round made when the wallet is opened, where a withdrawal
  // is still open, for `needsUnlock` to be known before anything reads it.
  async #checkWithdrawals(atOpen = false): Promise<Withdrawal[]> {
    const changed: Withdrawal[] = [];
    const all = await this.#call(async (raw) => {
      if (atOpen && !(raw.withdrawal_states() as { state: string }[]).some((w) => w.state !== "payout_recorded")) return [];
      const before = this.#withdrawalsOf(raw);
      this.#withdrawalsChecked = Date.now();
      this.#settleInDoubt(raw);
      const views: { id: number; needs_token: boolean; held: boolean }[] = await raw.withdrawals(undefined, undefined);
      // The withdrawals whose bridge said this round that it holds the claim.
      const held = new Set(views.filter((w) => w.held).map((w) => w.id));
      const says = new Map<number, boolean>();
      for (const { id } of views.filter((w) => w.needs_token)) {
        let gate: Gate | null;
        try {
          gate = (await raw.bridge_status(BigInt(id))).gate;
        } catch {
          continue;
        }
        if (!gate) {
          says.set(id, false);
          continue;
        }
        this.#settleTokens(raw, gate);
        const token = this.#takeToken(raw, gate);
        if (!token) {
          says.set(id, true);
          continue;
        }
        // Whether the wallet gave the token to the withdrawal; not known if the call fails.
        let given: boolean | null = null;
        let retried: { needs_token: boolean; token_tried: boolean; held: boolean } | undefined;
        try {
          retried = await raw.retry_withdrawal_claim(BigInt(id), token);
          given = retried!.token_tried === true;
        } finally {
          this.#returnToken(raw, gate, token, given);
        }
        if (retried?.held) held.add(id);
        // The token given was refused too: it waits for a post until a round finds another taken.
        else if (given && retried?.needs_token) says.set(id, true);
      }
      for (const w of raw.withdrawal_states() as { id: number; state: string }[]) {
        let needs = says.get(w.id);
        // A refusal this round (no token left, or the one offered refused)
        // stands over an earlier `held`: a record held is no promise to pay.
        if (w.state === "payout_recorded" || (held.has(w.id) && needs !== true)) needs = false;
        if (needs === true) this.#needTokens.add(String(w.id));
        else if (needs === false) this.#needTokens.delete(String(w.id));
      }
      const after = this.#withdrawalsOf(raw);
      for (const w of after) {
        const was = before.find((b) => b.id === w.id);
        if (was?.status !== w.status || was.needsUnlock !== w.needsUnlock) changed.push(w);
      }
      // Due again from its end: a round slowed by a bridge that does not
      // answer would otherwise hold the wallet's turn round after round.
      this.#withdrawalsChecked = Date.now();
      return after;
    });
    for (const withdrawal of changed) this.#emit({ type: "withdrawal_updated", withdrawal });
    return all;
  }

  // Make the claim of withdrawal `id`, which waits for a token
  // (`needsUnlock`), again with a token kept for `gate`, its bridge's, as a
  // round does for each such withdrawal (`#checkWithdrawals`), and by the
  // same rules: the token is taken before it is offered and given back if
  // the wallet did not give it (the bridge held the claim without), and
  // `needsUnlock` changes on the bridge's answer. One that does not wait
  // for a token is left as it is, and spends none. Runs in the caller's
  // wallet turn; returns the withdrawal if what it shows changed, for the
  // caller to announce once that turn is over.
  async #claimWithToken(raw: Raw, id: string, gate: Gate): Promise<Withdrawal | undefined> {
    if (!this.#needTokens.has(id)) return undefined;
    const before = this.#withdrawalsOf(raw).find((w) => w.id === id);
    this.#settleTokens(raw, gate);
    const token = this.#takeToken(raw, gate);
    // None left: it waits on.
    if (!token) return undefined;
    let given: boolean | null = null;
    let retried: { state: string; needs_token: boolean; token_tried: boolean; held: boolean };
    try {
      retried = await raw.retry_withdrawal_claim(paymentId(id), token);
      given = retried.token_tried === true;
    } finally {
      this.#returnToken(raw, gate, token, given);
    }
    // The token given was refused too: it waits for a post until a round finds another taken.
    const needs = given && retried.needs_token ? true : undefined;
    if (retried.state === "payout_recorded" || (retried.held && needs !== true)) this.#needTokens.delete(id);
    const after = this.#withdrawalsOf(raw).find((w) => w.id === id);
    return after && (before?.status !== after.status || before.needsUnlock !== after.needsUnlock) ? after : undefined;
  }

  // Whether the bridges are to be asked now: unsettled withdrawals are
  // followed closely; expired and rejected ones are claimed again too, less
  // often, so one that failed while the bridge was away is not left for good.
  #withdrawalsDue(raw: Raw): boolean {
    const states: { state: string }[] = raw.withdrawal_states();
    const since = Date.now() - this.#withdrawalsChecked;
    if (states.some((w) => w.state === "unclaimed" || w.state === "acknowledged")) return since >= 20_000;
    return states.some((w) => w.state === "expired" || w.state === "rejected") && since >= 300_000;
  }

  // Ask the payout service where the open Lightning payments stand and keep
  // what it says. The asking holds nothing of the wallet, so a slow service
  // holds up no other call; its answers are kept in one short turn. It is
  // not raced against `#lookup`'s timer: the module bounds each lookup by
  // itself and answers one that failed or timed out with its error, so one
  // slow payout does not throw away the answers of the others. Such a
  // batch can take minutes (each lookup bounded, a few at once), so one at
  // most is asked at a time: a check asked meanwhile is answered with the
  // batch in flight, and the sync round does not wait for it. After the
  // wallet is closed nothing it found is kept: the turn that keeps it is
  // refused.
  #checkLightning(): Promise<LightningPayment[]> {
    // Refused at once, not answered with a batch in flight that will be.
    if (this.#closed) return Promise.reject(closedError());
    this.#lightningRun ??= this.#askLightning().finally(() => {
      this.#lightningRun = null;
    });
    return this.#lightningRun;
  }

  async #askLightning(): Promise<LightningPayment[]> {
    const before: LightningView[] = await this.#call((raw) => raw.lightning_payments(false));
    this.#lightningChecked = Date.now();
    if (this.#closed) throw closedError();
    const statuses = await this.#raw.lightning_statuses();
    const after: LightningView[] = await this.#call(async (raw) => {
      const after: LightningView[] = await raw.apply_lightning_statuses(statuses);
      this.#retireSettled(raw, after);
      return after;
    });
    for (const p of after) {
      const was = before.find((b) => b.payout === p.payout);
      if (was?.state !== p.state || was.reason !== p.reason) this.#emit({ type: "lightning_updated", payment: toLightningPayment(p) });
    }
    return after.map(toLightningPayment).reverse();
  }

  // Remove the intent of a payment asked without one, which made nothing,
  // from storage. A write that fails leaves it there, passed over while
  // `#answered` holds it, and removed by a later call or the sync.
  #forgetPending(raw: Raw, intent: string): void {
    try {
      const kept = this.#kept(raw);
      kept.pending = kept.pending.filter((p) => p.intent !== intent);
      this.#keep(kept);
      this.#answered.delete(intent);
    } catch {}
  }

  // The outcome of the payment asked under `intent` was given to the
  // caller: once the caller has had its turn with it, a later task, its
  // entry is marked heard. Marked before, a restart from what was stored
  // in between, with the outcome lost, would read as heard, and a retry
  // would pay again. A wallet closed by then marks it in its last turn if
  // the outcome was already given when `close` was called (see there);
  // closed before, it marks nothing: the entry, left unheard, answers a
  // retry in the next session with this payment.
  #heard(intent: string): void {
    this.#undelivered.add(intent);
    setTimeout(() => {
      this.#undelivered.delete(intent);
      if (this.#closed) return;
      this.#call((raw) => this.#hear(raw, intent)).catch(() => {});
    }, 0);
  }

  // Mark a payment's entry as heard: its outcome reached the caller. A
  // write that fails leaves `#answered` to say so in this session, and the
  // sync to write it (`#retireSettled`).
  #hear(raw: Raw, intent: string): void {
    try {
      const kept = this.#kept(raw);
      const entry = kept.pending.find((p) => p.intent === intent);
      if (!entry || entry.heard) return;
      entry.heard = true;
      this.#keep(kept);
    } catch {}
  }

  // Forget the payments asked without an intent whose record is final
  // (SETTLED_LIGHTNING): paid, or refunded, which pays nothing more, once
  // their outcome was heard, so the record does not grow with every
  // payment. One never heard (the call failed as `unknown`, or the page or
  // process ended) stays for a retry to be answered with, for a day after
  // the sync first found it settled. One under which no payment was made
  // (a call refused for an earlier payment cut short) has nothing to answer
  // with, and goes a day after it was asked. One lost or kept may still pay
  // or return the debit, and stays; `forgetAttempt` lets it go. `payments`
  // is every Lightning payment of the wallet.
  #retireSettled(raw: Raw, payments: LightningView[]): void {
    const kept = this.#kept(raw);
    const records = new Map(payments.map((p) => [p.intent, p]));
    const now = Date.now();
    let marked = false;
    const retired = kept.pending.filter((p) => {
      const record = records.get(p.intent);
      if (!record) return now - (p.at ?? 0) >= UNHEARD_MS;
      // Heard in this session, and its caller had it: as `#hear` would have written.
      const heard = p.heard || (this.#answered.has(p.intent) && !this.#undelivered.has(p.intent));
      if (heard && !p.heard && !SETTLED_LIGHTNING.includes(record.state)) {
        p.heard = true;
        marked = true;
      }
      if (!SETTLED_LIGHTNING.includes(record.state)) return false;
      if (heard) return true;
      if (p.settled === undefined) {
        p.settled = now;
        marked = true;
      }
      return now - p.settled >= UNHEARD_MS;
    });
    if (!retired.length && !marked) return;
    kept.pending = kept.pending.filter((p) => !retired.includes(p));
    this.#keep(kept);
    for (const p of retired) this.#answered.delete(p.intent);
  }

  // A lookup the module makes with nothing of the wallet held: it is not
  // queued, and given up after 30 s, a later answer being ignored. Refused
  // once `close` is called, as a queued call is. `close` does not wait for
  // one under way: the module's lookups (and `lightning_statuses`) own what
  // they need of the wallet, so it can be freed while one is out, and they
  // write nothing to storage.
  #lookup(ask: (raw: Raw) => Promise<any>): Promise<any> {
    if (this.#closed) return Promise.reject(closedError());
    let timer: ReturnType<typeof setTimeout>;
    const late = new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error("the Lightning payout service did not answer")), 30_000);
    });
    return Promise.race([ask(this.#raw), late]).finally(() => clearTimeout(timer));
  }

  #invoice(raw: Raw, invoice: string): LightningInvoice {
    const read = raw.parse_lightning_invoice(invoice.trim().replace(/^lightning:/i, ""), undefined);
    // The payout service pays whole sats.
    if (read.amount_msat != null && read.amount_msat % 1000) {
      throw new Error("the invoice names a fraction of a sat: use one for whole sats, or one without an amount");
    }
    return {
      encodedInvoice: read.invoice,
      paymentHash: read.payment_hash,
      expiresAt: new Date(read.expires_at * 1000),
      amountSats: read.amount_msat == null ? undefined : read.amount_msat / 1000,
    };
  }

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
    // Whether a withdrawal waits for a post is known only by asking its
    // bridge: asked in the wallet's first turn, so that every later call,
    // with the sync off too, reads what the bridge said. Each withdrawal
    // names its own bridge, so it is asked whether or not the network names
    // one now; a wallet with none open asks nothing.
    this.#checkWithdrawals(true).catch((error) => {
      if (!this.#closed) this.#emit({ type: "sync_error", step: "withdrawals", error });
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
   * Withdraw `amount` sats to a Bitcoin address through the network's
   * bridge, which pays the address the amount less its network fee.
   * Resolves once the withdrawal's coin is published; {@link start} then
   * sends its claim until the bridge holds it, and follows it. At a bridge
   * with a post gate it goes out with the next token kept
   * ({@link Withdrawals.unlock}): one the bridge will not take, which the
   * module asks before it makes any coin, is spent and passed over for the
   * next, and with none left the call ends (`noTokens`).
   *
   * An address this wallet already withdrew to is refused (`scriptReused`)
   * unless `reuseAddress` is given: payouts are public on Bitcoin, and two
   * to one address are linked there. Throws a {@link PaymentError}.
   */
  async withdraw(to: string, amount: number | bigint, options: { reuseAddress?: boolean } = {}): Promise<Withdrawal> {
    let outcome: PaymentError["paymentOutcome"] = "not-made";
    try {
      const value = payable(amount, "amountSats");
      return await this.#call(async (raw) => {
        const make = (token?: string): Promise<{ id: number }> => {
          outcome = "unknown";
          return raw.withdraw(to.trim(), value, token, 0, options.reuseAddress === true);
        };
        // With the next kept token the bridge will take, at a bridge with a
        // post gate. The wallet takes only the bridge's own refusal of a token
        // (spent, or not of its gate) as one, so a refused token is spent and
        // the next is tried: a restored wallet finds its unspent ones that way.
        const withToken = async (gate: Gate): Promise<{ id: number }> => {
          this.#settleTokens(raw, gate);
          let refused = 0;
          for (;;) {
            outcome = "not-made";
            const token = this.#takeToken(raw, gate);
            if (!token) {
              // The tokens derive from the wallet's seed and the gate's epoch,
              // so any post gives a wallet the same batch again: one used up
              // stays so until the bridge starts a new epoch.
              throw Object.assign(
                new Error(
                  refused || keptGate(this.#kept(raw), gate)
                    ? `this wallet's withdrawal tokens for the bridge's epoch are used up${refused ? ` (the bridge refused the ${refused} left as spent or not its own)` : ""}: another post gives the same ones, and new ones come only with the bridge's next epoch`
                    : "no withdrawal token is kept for this bridge: unlock withdrawals with a post first",
                ),
                { noTokens: true },
              );
            }
            // What became of the token, as `#returnToken` takes it; null while that cannot be said, which leaves it reserved.
            let used: boolean | null = true;
            try {
              return await make(token);
            } catch (e: any) {
              const did = OUTCOMES.includes(e?.paymentOutcome) ? e.paymentOutcome : "unknown";
              const passedOver = did === "not-made" && e.tokenRefused === true;
              if (did === "unknown") {
                used = null;
              } else if (did === "not-made" && !passedOver) {
                // Nothing was made: the token is given back when the wallet knows of no withdrawal with it.
                try {
                  used = raw.withdrawal_token_used(token);
                } catch {
                  used = null;
                }
              }
              if (!passedOver) throw e;
              refused += 1;
            } finally {
              this.#returnToken(raw, gate, token, used);
            }
          }
        };
        const gate: Gate | null = (await raw.bridge_status(undefined)).gate;
        const made = gate ? await withToken(gate) : await make();
        // The money moved: what follows must not read as a failed withdrawal.
        outcome = "made";
        // A claim the bridge does not hold yet is made with the next sync round.
        this.#withdrawalsChecked = 0;
        let withdrawal: Withdrawal | undefined;
        try {
          withdrawal = this.#withdrawalsOf(raw).find((w) => w.id === String(made.id));
        } catch {}
        if (!withdrawal) {
          throw Object.assign(new Error("the withdrawal was made, but could not be read back from the history"), {
            withdrawalId: made.id,
          });
        }
        return withdrawal;
      });
    } catch (e: any) {
      if (e && typeof e === "object" && !e.paymentOutcome) e.paymentOutcome = outcome;
      throw e;
    }
  }

  /** What the bridge would take from a withdrawal of `amount` sats to `address`, before anything is spent. */
  withdrawalFeeQuote(address: string, amountSats: number | bigint): Promise<WithdrawalFeeQuote> {
    return this.#call(async (raw) => {
      const amount = Number(payable(amountSats, "amountSats"));
      const type: string | undefined = raw.l1_address_type(address);
      if (!type) throw new TypeError("this is not a Bitcoin address this network withdraws to");
      const status = await raw.bridge_status(undefined);
      if (!status.scripts.includes(type)) throw new Error(`the bridge does not pay ${type} addresses`);
      if (amount < status.min_value) throw new Error(`the bridge pays out at least ${status.min_value} sats`);
      if (status.max_value != null && amount > status.max_value) {
        throw new Error(`the bridge pays out at most ${status.max_value} sats at a time`);
      }
      const fee: number | undefined = status.fees[type];
      return { addressType: type, feeSats: fee, receivedSats: fee === undefined ? undefined : amount - fee };
    });
  }

  /**
   * Pay a BOLT11 invoice or a Lightning address through the network's
   * payout service: the payee receives the amount (the invoice's, else
   * `amountSats`), and the wallet transfers it plus `maxFeeSats`, the routing
   * fee cap, to the service, which sends back what it did not use of the
   * cap, and all of it if Lightning fails. Resolves once that transfer is
   * published; {@link start} follows the payment. For an address, `metadata`
   * is its payment details as the payer saw them
   * ({@link Lightning.lookupAddress}): it is paid only under those.
   *
   * Asked again under an `intent`, the same payment is answered with the
   * first and pays nothing (`recovered`); another payment under it is
   * refused. Without one, a payment is remembered in the wallet's storage,
   * an invoice by itself and an address with its amount, until the sync
   * finds it paid or refunded and its result was returned, or for a day
   * after that if its result never was, and asking it again
   * meanwhile for the same amount is answered with the latest such payment,
   * whatever fee cap is asked now, unless its result was returned: so one
   * whose outcome was never heard (the page or process ended, or it failed
   * as `unknown`) is answered, after a restart too (an outcome is stored as
   * heard only once the caller has had a turn with it), and a payment repeated
   * after its result was returned pays again. That matters most for a
   * Lightning address, which gives a new invoice every time. A call for
   * another amount, or with an `intent` of its own, for a payment so
   * remembered and never heard is refused (`earlierIntent`), and it stays remembered;
   * {@link Lightning.forgetAttempt} lets it go, to pay again on purpose. Throws a
   * {@link PaymentError}.
   */
  async payLightning(
    payment: ({ invoice: string } | { address: string; metadata?: string }) & {
      amountSats?: number | bigint;
      maxFeeSats: number | bigint;
      intent?: string;
    },
  ): Promise<LightningPayment & { recovered: boolean }> {
    // The intent of a payment whose outcome this call gives, marked heard after (`#heard`).
    let heard: string | undefined;
    try {
      return await this.#call(async (raw) => {
        let to: string;
        let amount: bigint;
        let cap: bigint;
        let intent = payment.intent;
        let pending: Kept["pending"][number] | undefined;
        let earlier: LightningView | undefined;
        let before: Set<number> | null;
        let amountSats: number | undefined;
        const metadata = "address" in payment ? payment.metadata : undefined;
        // The payment's outcome goes to the caller. One made, or answered
        // with a payment made, keeps its entry in storage until the sync
        // finds it settled, marked heard once the caller has it (`#heard`):
        // it answers no later call, in this session from now on.
        const answered = () => {
          if (!pending) return;
          this.#answered.add(pending.intent);
          heard = pending.intent;
        };
        // One that made nothing has nothing to be answered with: its entry
        // goes now, before its caller has the outcome too, as a retry after
        // a restart in between pays for the first time.
        const madeNothing = () => {
          if (!pending) return;
          this.#answered.add(pending.intent);
          this.#forgetPending(raw, pending.intent);
        };
        // Nothing is spent before `pay_lightning` is asked: a failure until then made nothing.
        try {
          cap = sats(payment.maxFeeSats, "maxFeeSats");
          amountSats = payment.amountSats === undefined ? undefined : Number(payable(payment.amountSats, "amountSats"));
          // An earlier payment is looked for by what is paid as it is spelt,
          // before the invoice is read: an invoice about to expire is
          // refused there, and the payment it already got must still answer.
          const asked = ("address" in payment ? payment.address : payment.invoice).trim().replace(/^lightning:/i, "").toLowerCase();
          const kept = this.#kept(raw);
          // An invoice is one payment whatever is asked of it; an address is
          // paid anew every time, so the amount tells its payments apart.
          const key = await digest([kept.owner, asked, "address" in payment ? String(amountSats) : ""]);
          const details = await digest([metadata ?? null, String(cap), String(amountSats ?? "")]);
          // The latest payment of the same terms, unless its outcome was
          // given (`heard`, or in this session): then this call is a new payment. An older one of the
          // same terms never answers in its place: it was superseded when the
          // newer one was asked, and stays only until settled.
          pending = [...kept.pending].reverse().find((p) => p.key === key && !p.superseded);
          if (pending && (pending.heard || this.#answered.has(pending.intent))) pending = undefined;
          if (intent === undefined) {
            intent = pending?.intent;
          } else if (pending && pending.intent !== intent) {
            // The same payment asked without an intent was never heard of: under
            // a new one it would be paid again, as an address is, settled or
            // not. Asked under that intent it is answered; forgotten first
            // (`forgetAttempt`), it is the caller's to repeat.
            throw Object.assign(
              new Error(
                "this payment was asked before without an intent, and its outcome never reached the caller: check the Lightning payments, then ask it under that intent or forget that attempt",
              ),
              { earlierIntent: pending.intent },
            );
          }
          if (intent !== undefined) {
            earlier = ((await raw.lightning_payments(false)) as LightningView[]).find((p) => p.intent === intent && p.payment != null);
          }
          // A payment remembered unheard is answered only for the same
          // destination and amount: an invoice without an amount is
          // remembered by itself, so another amount asks for a payment that
          // one is not. The fee cap changes nothing the payee gets, so a
          // payment made is answered whatever cap is asked now. Refused, and
          // the entry stays, for the caller to look at the payments first.
          const mismatch = () =>
            Object.assign(
              new Error(
                "this payment was asked before, under another amount, fee or other details, and never heard of: check the Lightning payments before starting another",
              ),
              { earlierIntent: pending!.intent },
            );
          if (earlier) {
            // A caller's own intent may have been given to something else: that is said, not answered as this payment.
            const same = earlier.to.toLowerCase() === asked && (amountSats === undefined || amountSats === earlier.amount);
            if (!same) {
              if (pending) throw mismatch();
              throw Object.assign(new Error(`the intent "${intent}" was given to another Lightning payment, which was made`), {
                paidIntents: [intent],
                paymentIdsPaid: [earlier.payment],
              });
            }
            answered();
            return { ...toLightningPayment(earlier), recovered: true };
          }
          // Nothing was made under it: asked under another fee cap or other details, it is not this request's to make.
          if (pending && payment.intent === undefined && pending.details !== details) throw mismatch();
          const address = "address" in payment ? lightningAddress(payment.address) : null;
          if ("address" in payment && !address) throw new TypeError(`"${payment.address}" is not a Lightning address`);
          const invoice = "invoice" in payment ? this.#invoice(raw, payment.invoice) : undefined;
          if (invoice?.amountSats !== undefined && amountSats !== undefined && amountSats !== invoice.amountSats) {
            throw new TypeError(`the invoice is for ${invoice.amountSats} sats`);
          }
          to = address ?? invoice!.encodedInvoice;
          amount = payable((invoice?.amountSats ?? amountSats) as number, "amountSats");
          if (intent === undefined) {
            intent = `lightning-${Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("")}`;
            pending = { key, details, intent, at: Date.now() };
            for (const p of kept.pending) if (p.key === key) p.superseded = true;
            kept.pending.push(pending);
            this.#keep(kept);
          }
          before = sentIds(raw);
        } catch (e) {
          throw withOutcome(e, "not-made");
        }
        let made: LightningView;
        try {
          made = await raw.pay_lightning(to, amount, metadata, intent, 0, cap);
        } catch (e) {
          const outcome = lightningOutcome(e, before, sentIds(raw));
          // An attempt whose outcome is unknown stays unanswered, for the
          // next one to be answered with it, and so does a refusal for an
          // earlier payment cut short, which reads as unknown to the caller.
          // One made is told so, as a success is, and finished by the sync.
          if (outcome !== "unknown" && !(e as any)?.paymentInterrupted) {
            if (outcome === "made") answered();
            else madeNothing();
          }
          throw withOutcome(e, outcome);
        }
        answered();
        this.#lightningChecked = 0;
        // Answered with a payment made before, if the history gained no transfer in this call.
        const after = sentIds(raw);
        return { ...toLightningPayment(made), recovered: before && after ? [...after].every((id) => before.has(id)) : false };
      });
    } catch (e) {
      // What never reached the wallet, as when it is closed, made nothing.
      throw withOutcome(e, "not-made");
    } finally {
      if (heard !== undefined) this.#heard(heard);
    }
  }

  /**
   * The routing fee cap the payout service quotes for paying `to`, an
   * invoice or a Lightning address, in sats: what to give {@link payLightning}
   * as `maxFeeSats`. `amountSats` is what the payee is to receive, for an
   * invoice that names no amount and for an address; the service reads it
   * as a total the fee comes out of, and so refuses one within a fee of its
   * minimum. An estimate from the service's view of the Lightning graph;
   * nothing is sent or reserved.
   */
  async lightningFeeQuote(to: string, amountSats?: number | bigint): Promise<number> {
    // Refused once close is called, before each request: nothing of the payee or amount leaves after.
    if (this.#closed) throw closedError();
    const address = lightningAddress(to);
    const invoice = address ? undefined : await this.#call((raw) => this.#invoice(raw, to));
    const amount = Number(payable((invoice?.amountSats ?? amountSats) as number | bigint, "amountSats"));
    if (this.#closed) throw closedError();
    // The service is the one the bridge's status names now, as a payment reads it there.
    const bridge = this.#sdk.network.withdraw;
    if (!bridge) throw new Error("this network names no bridge to withdraw through");
    const status = await fetch(`${bridge.replace(/\/+$/, "")}/status`, {
      signal: AbortSignal.timeout(10_000),
      credentials: "omit",
      redirect: "error",
    });
    const body = status.ok ? await boundedText(status, MAX_BRIDGE_STATUS_BYTES) : null;
    if (body == null || !this.#module.usable_bridge_status(body)) {
      throw new Error("the bridge names no usable Lightning payout service");
    }
    const service: string = JSON.parse(body).lightning;
    if (this.#closed) throw closedError();
    const response = await fetch(`${service.replace(/\/+$/, "")}/fee-quote`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ to: address ?? invoice!.encodedInvoice, sats: amount }),
      signal: AbortSignal.timeout(30_000),
      credentials: "omit",
      redirect: "error",
    });
    // A quote is a few bytes: what is longer is not read on.
    const text = await boundedText(response, MAX_FEE_QUOTE_BYTES).catch(() => null);
    if (!response.ok) {
      // The service's own reason when it refuses the amount or the payee: one short line.
      const reason = response.status === 422 ? (text ?? "").trim() : "";
      throw new Error(reason && reason.length <= 200 && !/[\r\n<]/.test(reason) ? reason : "no routing fee quote is available");
    }
    let cap: any;
    try {
      cap = JSON.parse(text ?? "")?.fee_cap_sats;
    } catch {}
    if (!Number.isSafeInteger(cap) || cap < 0) throw new Error("the payout service gave no usable routing fee quote");
    return cap;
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
   * wallet's payments, deliver their proofs, receive coins, follow
   * withdrawals and Lightning payments and update the backup. A failed step
   * is reported as a `sync_error` event and tried again by the next round.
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
    // Withdrawals and Lightning payments are followed as often as the wallet
    // app follows them: a withdrawal already spent is claimed at the bridge
    // it was made for, whether or not the network names one now, and a
    // Lightning payment is asked about at the service it was made through.
    const follow = async (name: string, check: () => Promise<unknown>) => {
      try {
        await check();
      } catch (error) {
        // Closed: the round stops quietly, as its steps do.
        if (!this.#closed) this.#emit({ type: "sync_error", step: name, error });
      }
    };
    await follow("withdrawals", async () => {
      if (await this.#call((raw) => this.#withdrawalsDue(raw))) await this.#checkWithdrawals();
    });
    // Payments settled since are forgotten here too, whether or not one is still open.
    const open = async (raw: Raw) => {
      const payments: LightningView[] = await raw.lightning_payments(false);
      this.#retireSettled(raw, payments);
      return payments.some((p) => OPEN_LIGHTNING.includes(p.state));
    };
    // Started, not waited for: a batch of slow lookups holds up neither the
    // backup nor the next round, and the round starts none while one is in
    // flight. Its failure is said as the round's are.
    await follow("lightning", async () => {
      if (this.#lightningRun || Date.now() - this.#lightningChecked < 15_000 || !(await this.#call(open))) return;
      this.#checkLightning().catch((error) => {
        if (!this.#closed) this.#emit({ type: "sync_error", step: "lightning", error });
      });
    });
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
    // The Lightning payments whose outcome was given before this call, not
    // yet marked heard in storage (`#heard`). `#heard` runs in the
    // `finally` of `payLightning`, synchronously before its promise is
    // fulfilled, so the caller's reactions are queued with nothing able to
    // run in between; `close` is a call of its own, made in a later job. So
    // an intent `#undelivered` holds now is one whose result is already in
    // its caller's hands, as when `close` is called from the caller's own
    // continuation after `await payLightning(...)`: it is marked heard in
    // the last queued turn, before the wallet is freed, or paying the same
    // terms again in the next session would be answered with it. One whose
    // call is still in the queue now is given its outcome only after: its
    // entry stays unheard, for a retry to be answered with it.
    const delivered = this.#closing ? [] : [...this.#undelivered];
    this.#closed = true;
    this.#closing ??= (async () => {
      this.stop();
      if (delivered.length) {
        this.#call((raw) => {
          for (const intent of delivered) this.#hear(raw, intent);
        }, true).catch(() => {});
      }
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
