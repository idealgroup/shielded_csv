/**
 * Shielded CSV wallet SDK: one class, `ShieldedWallet`, shaped like Spark's
 * `SparkWallet`.
 *
 * ```js
 * import { ShieldedWallet, ShieldedWalletEvent } from "./index.js";
 *
 * const { wallet, mnemonic } = await ShieldedWallet.initialize();
 * if (mnemonic) showOnce(mnemonic); // a new wallet's 12 backup words
 *
 * wallet.on(ShieldedWalletEvent.TransferClaimed, (transferId, newBalance) => {
 *   console.log(`received ${transferId}, balance ${newBalance}`);
 * });
 *
 * const { invoice } = await wallet.createInvoice({ amountSats: 1000, memo: "coffee" });
 * show(invoice.encodedInvoice); // the payer's wallet transfers to it
 *
 * await wallet.transfer({ receiverAddress: theirInvoiceOrAddress, amountSats: 1000 });
 * console.log((await wallet.getBalance()).balance, await wallet.getTransfers());
 *
 * await wallet.cleanup();
 * ```
 *
 * What differs from Spark is said where it does: the wallet is kept on this
 * device (`localStorage`, or the `storage` given), a transfer settles with
 * the next block, and an `intent` makes a retried transfer safe.
 */
import { connect, lightningOf, MAX_TIMER_MS, servedModuleHash, waitTime } from "./engine.js";
import type {
  ConnectOptions,
  Contacts,
  Couriers,
  Gifts,
  GiftStatus,
  IncomingCoin,
  Lightning,
  LightningPayment,
  NetworkConfig,
  PaymentError as EnginePaymentError,
  PublisherStatus,
  Recipient,
  RequestStatus,
  Sdk,
  Steps,
  Transfer,
  Wallet,
  Withdrawal,
  WithdrawalFeeQuote,
  Withdrawals,
} from "./engine.js";

import { WalletNotFoundError } from "./engine.js";

export { DEFAULT_SOURCE, WalletInUseError, WalletNotFoundError } from "./engine.js";
export type {
  Contact,
  ContactRef,
  Contacts,
  Couriers,
  CreatedCoin,
  Delivery,
  GiftClaim,
  GiftStatus,
  Gifts,
  IncomingRequest,
  Introduction,
  LedgerState,
  Lightning,
  LightningAddress,
  LightningInvoice,
  LightningPayment,
  LightningTerms,
  NetworkConfig,
  Published,
  PublisherStatus,
  RatchetResult,
  ReceivedRequest,
  SentRequest,
  Steps,
  UnlockError,
  WalletStorage,
  Withdrawal,
  WithdrawalFeeQuote,
  WithdrawalGate,
  WithdrawalStatus,
  Withdrawals,
} from "./engine.js";

/** The wallet's events, for {@link ShieldedWallet.on}. */
export const ShieldedWalletEvent = {
  /** `(transferId, newBalance)`: an incoming transfer was credited. */
  TransferClaimed: "transfer:claimed",
  /** `(transferId, newBalance)`: an outgoing transfer's block landed: it is settled. */
  TransferConfirmed: "transfer:confirmed",
  /**
   * `(transferId)`: an outgoing transfer was handed to the receiver's
   * courier. That is usually before its block lands: it says the receiver
   * can see the transfer coming, not that it is settled.
   */
  TransferDelivered: "transfer:delivered",
  /**
   * `(pending)`: a transfer to this wallet was seen whose block has not
   * landed. It is not in the balance yet; `transfer:claimed` follows when it
   * is. `pending.coin` is the `coin` of that later transfer.
   */
  TransferIncoming: "transfer:incoming",
  /** `(newBalance)`: the balance changed. */
  BalanceUpdated: "balance:updated",
  /** `(withdrawal)`: a withdrawal's status, or whether it needs a post, changed. */
  WithdrawalUpdated: "withdrawal:updated",
  /** `(payment)`: a Lightning payment's status or reason changed. */
  LightningPaymentUpdated: "lightning:updated",
  /** `()`: contacts, introductions or the requests between contacts changed. Not raised for a payment. */
  MailArrived: "mail:arrived",
  /**
   * `(step, error)`: a step of the background sync failed; the next round
   * tries it again. Step `gift_cleanup`: a claimed gift is in the balance,
   * but its own keyfile could not be removed; claiming it again removes it.
   */
  SyncError: "sync:error",
} as const;

/** What a listener of each event is called with. */
export interface ShieldedWalletEvents {
  "transfer:claimed": (transferId: string, newBalance: bigint) => void;
  "transfer:confirmed": (transferId: string, newBalance: bigint) => void;
  "transfer:delivered": (transferId: string) => void;
  "transfer:incoming": (pending: PendingTransfer) => void;
  "balance:updated": (newBalance: bigint) => void;
  "withdrawal:updated": (withdrawal: Withdrawal) => void;
  "lightning:updated": (payment: LightningPayment) => void;
  "mail:arrived": () => void;
  "sync:error": (step: string, error: unknown) => void;
}

export interface WalletOptions {
  /** The network to use instead of the one the source's manifest describes. */
  network?: NetworkConfig;
  /**
   * Base URL serving `manifest.json` and the wallet module it names. The
   * module runs with the wallet's keys: keep this a constant, never a value
   * from the URL or from a user.
   */
  source?: string;
  /**
   * Run this build of the wallet module and no other: the 64 hex digits
   * {@link ShieldedWallet.getModuleHash} gives for a build you trust. The
   * build is fetched from its own directory under `source` and checked
   * against the hash before any of it runs, so the host cannot hand your
   * users other code; it keeps loading while the source keeps that build.
   * Without it, whatever build the source names is run as served. The
   * network description still comes from the source: pass `network` to
   * fix that too. In a page with a Content Security Policy the module is
   * then imported from a `blob:` URL, which `script-src` must allow.
   */
  moduleHash?: string;
  /**
   * Keep the wallet here instead of in the page's `localStorage`: an object
   * with `getItem`, `setItem` and `removeItem` whose `setItem` has stored
   * the value by the time it returns. One storage per page or process.
   * The page's `localStorage` passed here, or `null`, is the default store,
   * as if none were.
   */
  storage?: ConnectOptions["storage"];
  /**
   * Which wallet of the storage: a name of your choosing, 1 to 64 of the
   * characters `A-Z`, `a-z`, `0-9`, `_` and `-`. Each name is a wallet of
   * its own, with its own 12 words, and any number of them can be open at
   * once. Without a name it is the storage's unnamed wallet. A storage keeps
   * a wallet once: restoring or importing one it holds under another name
   * is refused.
   */
  name?: string;
  /** The wallet app {@link ShieldedWallet.getPayLink} links to. */
  walletUrl?: string;
  /** An already loaded wallet module, instead of importing it from `source`. */
  module?: unknown;
  /**
   * Run the background sync (confirm, deliver, receive, follow withdrawals
   * and Lightning payments, back up), every `syncIntervalMs` (4000; from 250
   * to 2147483647, the longest a timer holds). On by default; turn it off
   * only to drive the wallet yourself with {@link ShieldedWallet.steps}.
   */
  sync?: boolean;
  syncIntervalMs?: number;
}

export interface InitializeParams {
  /**
   * The 12 words of a wallet to bring back. Without them the wallet stored
   * here is opened, or a new one is made. (A seed is not taken, only words.)
   */
  mnemonicOrSeed?: string;
  /**
   * Without words: whether a wallet is made when none is stored here. On by
   * default. With `false`, `initialize` throws {@link WalletNotFoundError}
   * instead, so a mistyped `name` or a wrong directory is an error and not
   * a new, empty wallet.
   */
  create?: boolean;
  /** With words: put their wallet in place of another one stored here. Off by default. */
  replace?: boolean;
  options?: WalletOptions;
}

/** A transfer to this wallet whose block has not landed: seen, not yet in the balance. */
export interface PendingTransfer {
  /** The coin's identifier, hex: the `coin` of the transfer it becomes. */
  coin: string;
  /** The address it pays, hex: `invoice.address` of the invoice it settles. */
  address: string;
  /** In sats. */
  totalValue: number;
  createdTime: Date | undefined;
}

/**
 * What a failed `transfer`, `batchTransfer`, `gifts.give`, `withdraw`,
 * `payLightningInvoice` or `lightning.payAddress` throws. `paymentOutcome`
 * says what happened to the money:
 *
 * - `not-made`: nothing was made, and the call may be made again;
 * - `paid-before`: nothing was made now, because intents of this call
 *   (`paidIntents`) were paid earlier, by the transfers `paymentIdsPaid`.
 *   That earlier payment stands: do not retry it;
 * - `made`: the transfers `paymentIds` (for a withdrawal, `withdrawalId`)
 *   are in the wallet and the sync finishes them: never pay it again;
 * - `unknown`: look at the history before paying again. Also what a call
 *   refused with `paymentInterrupted` has: it made nothing, but an earlier
 *   payment that was cut short stands (`interruptedIds`), and may well be
 *   the one this call meant to make.
 */
export interface PaymentError
  extends Omit<EnginePaymentError, "paymentOutcome" | "paymentIds" | "paymentIdsPaid" | "interruptedIds" | "withdrawalId"> {
  paymentOutcome: "made" | "not-made" | "paid-before" | "unknown";
  /** Transfer ids, as {@link WalletTransfer.id}. */
  paymentIds?: string[];
  paymentIdsPaid?: string[];
  interruptedIds?: string[];
  /** A withdrawal that failed with its coin made: its transfer, which the sync finishes. Never withdraw it again. */
  withdrawalId?: string;
}

/** A transfer in the wallet's history. */
export interface WalletTransfer {
  id: string;
  transferDirection: "INCOMING" | "OUTGOING";
  /** In sats. */
  totalValue: number;
  /**
   * Where it stands in the ledger. `PENDING`: made, not yet published.
   * `PUBLISHED`: with the publisher, its block not landed. `L2_CONFIRMED` /
   * `CONFIRMED`: in the ledger: settled.
   */
  status: "PENDING" | "PUBLISHED" | "L2_CONFIRMED" | "CONFIRMED";
  /**
   * Outgoing only: how far it got toward the receiver, whatever `status`
   * says. `NONE`: not handed over. `ANNOUNCED`: handed to the receiver's
   * courier before its block landed, so the receiver sees it coming.
   * `DELIVERED`: its finished proof was handed over, to the courier or with
   * `getTransferProof`. `FAILED`: the courier refused it; the sync tries
   * again.
   */
  delivery?: "NONE" | "ANNOUNCED" | "DELIVERED" | "FAILED";
  createdTime: Date | undefined;
  /**
   * The address paid (outgoing) or paid at (incoming), hex. An invoice has
   * an address of its own (`invoice.address`), so for an incoming transfer
   * this says which invoice it settled.
   */
  address: string;
  /** The coin's identifier, hex. */
  coin: string;
  /** The Bitcoin transaction carrying it, once located. */
  txid: string | undefined;
  /** Outgoing: the id of the contact it went to. */
  contactId: number | undefined;
  /** Incoming: the card its payer attached, to add them with `contacts.add`. */
  payerCard: string | undefined;
  /** Set on the transfer that paid a withdrawal to a Bitcoin address: where that stands. */
  withdrawal: Withdrawal | undefined;
  /**
   * Set on the transfer to the payout service that pays a Lightning payment:
   * where that stands. What comes back of it (the fee not used, or all of
   * it when Lightning failed) is an incoming transfer of its own.
   */
  lightning: LightningPayment | undefined;
}

export interface TransferParams {
  /**
   * The receiver's address or invoice (`scsv1…`, `tscsv1…`, `rscsv1…`), or a
   * pay link that carries one.
   */
  receiverAddress: string;
  /** Required unless the invoice names an amount; must equal it if it does. */
  amountSats?: number | bigint;
  /**
   * Your name for this transfer, at most 128 bytes. A second transfer with
   * an intent already paid is refused, so a retry with the same intent never
   * pays twice. Without one, every call is a new transfer.
   */
  intent?: string;
  /** Tell this contact who paid: the id `contacts.attribution(receiverAddress)` names. */
  tell?: number;
  /** Send this wallet's card along, where `contacts.canAttachCard(receiverAddress)` says so. */
  attachCard?: boolean;
  /** Refuse if this wallet already paid or dismissed the invoice. */
  requireUnpaid?: boolean;
  /** Where the invoice was listed as open, which must still hold it. */
  listed?: Recipient["listed"];
}

export interface WithdrawParams {
  /** A Bitcoin address of the network's chain. */
  onchainAddress: string;
  /** What leaves the wallet, in sats. The bridge takes its network fee from it: {@link ShieldedWallet.getWithdrawalFeeQuote}. */
  amountSats: number | bigint;
  /**
   * Spark's parameter, taken so that code written for Spark runs. It changes
   * nothing: there is one speed here, the bridge paying once the
   * withdrawal's block has the confirmations its status names.
   */
  exitSpeed?: "FAST" | "MEDIUM" | "SLOW";
  /**
   * Withdraw to an address this wallet already withdrew to. Payouts are
   * public on Bitcoin and two to one address are linked there, so without
   * this such a withdrawal is refused (`scriptReused`) before anything is
   * spent. An address withdrawn to before is also what keeps a blind retry
   * from withdrawing twice, which this turns off.
   */
  reuseAddress?: boolean;
}

export interface PayLightningParams {
  /** A BOLT11 invoice (`lnbc…`, `lntb…`, `lnbcrt…`). */
  invoice: string;
  /**
   * The routing fee cap, in sats: the wallet is debited the amount plus
   * this, and what the route did not take comes back as an incoming
   * transfer. At most the service's `feeLimitSats`;
   * {@link ShieldedWallet.getLightningSendFeeEstimate} gives a figure. With
   * 0 the invoice is paid only over a route that charges nothing.
   */
  maxFeeSats: number | bigint;
  /** What the payee receives, for an invoice that names no amount. */
  amountSatsToSend?: number | bigint;
  /**
   * Your name for this payment, at most 128 bytes: asked again with it, the
   * payment is answered with the one already made and pays nothing, even
   * after a restart or with another fee. Another payment under a name
   * already used is refused.
   */
  intent?: string;
}

/** A Lightning payment as the call that made it returns it. */
export type LightningSend = LightningPayment & {
  /** This call paid nothing: the payment is one an earlier call made, under the same intent or of the same destination and amount with its outcome never heard. */
  recovered: boolean;
};

/** An invoice of this wallet, shaped like Spark's Lightning invoice result. */
export interface WalletInvoice {
  invoice: {
    /** The text to hand to the payer. */
    encodedInvoice: string;
    /** The address it pays, hex: the `address` of the transfer that settles it. */
    address: string;
    amountSats: number | undefined;
    memo: string | undefined;
  };
}

export interface InvoiceStatus {
  /** By confirmed transfers alone. */
  status: "OPEN" | "PARTLY_PAID" | "PAID";
  /** In all, by confirmed transfers: a bigint, since an address can receive more than a number holds exactly. */
  receivedSats: bigint;
  /** Handed over, its block not landed yet. A bigint, as `receivedSats`. */
  pendingSats: bigint;
  transferIds: string[];
}

/** An address or invoice as its text reads. */
export interface ParsedInvoice {
  address: string;
  amountSats: number | undefined;
  memo: string | undefined;
  /** The courier its proof goes through; none: the payer hands the proof over. */
  courier: string | undefined;
}

const STATUS = {
  pending: "PENDING",
  published: "PUBLISHED",
  l2_confirmed: "L2_CONFIRMED",
  confirmed: "CONFIRMED",
} as const;

function delivery(t: Transfer): WalletTransfer["delivery"] {
  if (t.direction !== "sent") return undefined;
  if (t.status === "delivery_failed") return "FAILED";
  return t.proof_delivered ? "DELIVERED" : t.handoff_delivered ? "ANNOUNCED" : "NONE";
}

function toPending(coin: IncomingCoin): PendingTransfer {
  return {
    coin: coin.coin,
    address: coin.address,
    totalValue: coin.amount,
    createdTime: coin.timestamp == null ? undefined : new Date(coin.timestamp * 1000),
  };
}

// A failure as this class throws it: its transfer ids as strings, like
// every id here, and a refusal for intents paid earlier told apart from
// one that may be tried again.
function paymentError(e: any, outcome?: PaymentError["paymentOutcome"]): any {
  const error = e !== null && typeof e === "object" ? e : new Error(String(e));
  for (const ids of ["paymentIds", "paymentIdsPaid", "interruptedIds"]) {
    if (Array.isArray(error[ids])) error[ids] = error[ids].map(String);
  }
  if (error.withdrawalId !== undefined) error.withdrawalId = String(error.withdrawalId);
  if (!error.paymentOutcome && outcome) error.paymentOutcome = outcome;
  if (error.paymentOutcome === "not-made" && error.paidIntents?.length) error.paymentOutcome = "paid-before";
  // Nothing was made now, but an earlier payment, cut short after it was
  // signed, stands: asked again without a look, this would be paid twice.
  if (error.paymentOutcome === "not-made" && error.paymentInterrupted) error.paymentOutcome = "unknown";
  return error;
}

// A total to wait for: more than 0 sats, and as large as a total can be
// (a bigint), where an amount to pay is at most what a number holds exactly.
function atLeastOne(minSats: number | bigint): bigint {
  if (typeof minSats !== "bigint" && !Number.isSafeInteger(minSats)) throw new TypeError("minSats must be a whole number of sats");
  if (minSats <= 0) throw new TypeError("minSats must be more than 0 sats");
  return BigInt(minSats);
}

function transferId(id: string): number {
  const number = Number(id);
  if (!/^(0|[1-9]\d*)$/.test(id) || !Number.isSafeInteger(number)) throw new TypeError(`"${id}" is not a transfer id`);
  return number;
}

/** A wallet. Make one with {@link ShieldedWallet.initialize}. */
export class ShieldedWallet {
  readonly #sdk: Sdk;
  readonly #wallet: Wallet;
  readonly #syncs: boolean;
  #listeners = new Map<string, Set<(...args: any[]) => void>>();
  #transfers: Promise<unknown> = Promise.resolve();
  #open = true;
  // Set as `cleanup` is called: from then on every call on the wallet is refused at once.
  #cleanup: Promise<void> | null = null;
  #balance: bigint | undefined;
  #address: Promise<string> | undefined;
  #reading: Promise<Map<string, bigint>> | null = null;

  /** The network this wallet is on. */
  readonly network: NetworkConfig;
  /** Contacts, and the requests and introductions exchanged with them. */
  readonly contacts: Contacts;
  /** Which couriers the wallet uses. */
  readonly couriers: Couriers;
  /**
   * Gifts: coins anyone holding a secret can sweep. `newSecret()` makes a
   * secret (store it before `give`), `getStatus(secret)` says where a gift
   * stands, `getAddress(secret)` its address.
   */
  readonly gifts: Gifts & {
    newSecret(): string;
    getStatus(secret: string): Promise<GiftStatus>;
    getAddress(secret: string): string;
  };
  /** The payment flow one step at a time, for a wallet initialized with `sync: false`. */
  readonly steps: Steps;
  /**
   * Withdrawals to Bitcoin besides {@link withdraw}: what the bridge pays
   * and whether it asks for a post on X first (`getStatus`), earning its
   * tokens with the post (`unlock`), and where each withdrawal stands.
   */
  readonly withdrawals: Withdrawals;
  /**
   * Lightning besides {@link payLightningInvoice}: the payout service's
   * terms, reading an invoice, looking up and paying a Lightning address
   * (`payAddress`), and where each payment stands.
   */
  readonly lightning: Lightning & {
    /**
     * Pay a Lightning address `amountSats`, with `maxFeeSats` and `intent`
     * as in {@link PayLightningParams}. `metadata` is the address's payment
     * details as the payer saw them (`lookupAddress`): the address is paid
     * only while it gives the same, and with none given, under whatever it
     * gives now. An address makes a new invoice for every payment, so
     * nothing but the `intent`, or this wallet's memory of a payment never
     * heard of, keeps a repeated call from paying twice.
     */
    payAddress(params: {
      address: string;
      amountSats: number | bigint;
      maxFeeSats: number | bigint;
      metadata?: string;
      intent?: string;
    }): Promise<LightningSend>;
  };

  private constructor(sdk: Sdk, wallet: Wallet, syncs: boolean) {
    this.#sdk = sdk;
    this.#wallet = wallet;
    this.#syncs = syncs;
    this.network = sdk.network;
    // Each refused once `cleanup` is called, as this class's own calls are.
    const guarded = <T extends object>(group: T): T =>
      Object.fromEntries(Object.entries(group).map(([name, call]) => [name, (...args: unknown[]) => this.#use(() => call(...args))])) as T;
    this.contacts = guarded(wallet.contacts);
    this.couriers = guarded(wallet.couriers);
    this.steps = guarded(wallet.steps);
    this.withdrawals = guarded(wallet.withdrawals);
    this.lightning = {
      ...guarded(wallet.lightning),
      payAddress: (params) => this.#spend(() => wallet.payLightning(params)),
    };
    this.gifts = {
      claim: (secret, options) => this.#use(() => wallet.gifts.claim(secret, options)),
      // A gift is paid by a transfer of this wallet, so it waits its turn as one.
      // Its options are read as the call is made, not at its turn.
      give: (secret, amount, options) => {
        let waitMs: number;
        try {
          waitMs = waitTime(options?.waitMs, 0);
        } catch (e) {
          return Promise.reject(paymentError(e, "not-made"));
        }
        return this.#spend(() => wallet.gifts.give(secret, amount, { waitMs }));
      },
      newSecret: () => sdk.newGiftSecret(),
      getStatus: (secret) => sdk.giftStatus(secret),
      getAddress: (secret) => sdk.giftAddress(secret),
    };
    // Spark's listeners get the new balance with a transfer: it is read
    // here, or is the last one known if the wallet is closing.
    const withBalance = (event: "transfer:claimed" | "transfer:confirmed") => (e: { transfer: Transfer }) => {
      wallet
        .balance()
        .then(
          (balance) => (this.#balance = BigInt(balance)),
          () => this.#balance,
        )
        .then((balance) => {
          if (balance !== undefined) this.#emit(event, String(e.transfer.id), balance);
        });
    };
    wallet.on("coin_received", withBalance("transfer:claimed"));
    wallet.on("payment_confirmed", withBalance("transfer:confirmed"));
    wallet.on("payment_delivered", (e) => this.#emit("transfer:delivered", String(e.transfer.id)));
    wallet.on("coin_incoming", (e) => this.#emit("transfer:incoming", toPending(e.coin)));
    wallet.on("balance_update", (e) => this.#emit("balance:updated", (this.#balance = BigInt(e.balance))));
    wallet.on("withdrawal_updated", (e) => this.#emit("withdrawal:updated", e.withdrawal));
    wallet.on("lightning_updated", (e) => this.#emit("lightning:updated", e.payment));
    wallet.on("mail_arrived", () => this.#emit("mail:arrived"));
    wallet.on("sync_error", (e) => this.#emit("sync:error", e.step, e.error));
  }

  /**
   * Open the wallet kept here, or make a new one, or bring one back from its
   * 12 words.
   *
   * - No `mnemonicOrSeed`: the stored wallet is opened; if there is none, a
   *   new one is made and its words are returned as `mnemonic`. Show them to
   *   the owner once: with them the wallet can be brought back. Where a
   *   wallet has to be there already (a server opening the wallet it runs
   *   on, a user's wallet opened by `options.name`), pass `create: false`:
   *   a missing one is then a {@link WalletNotFoundError}, not a new and
   *   empty wallet.
   * - With `mnemonicOrSeed`: the stored wallet is opened if it is that one.
   *   Otherwise the wallet is restored from its encrypted backup at the
   *   network's courier, which must exist: unlike Spark, the words alone do
   *   not rebuild a wallet, since its coins are kept by the wallet itself.
   *   Whatever is stored here, another wallet or a keyfile this version
   *   cannot read, is replaced only with `replace`.
   *
   * What is stored is looked at, and the wallet opened, made or restored,
   * under that wallet's lock and the storage's, held through both: another
   * tab or process cannot replace the wallet in between and have it opened
   * in place of the one these words name.
   *
   * Throws `WalletInUseError` if that wallet (`options.name`) is open
   * already, here or in another tab. In a page it needs a secure context
   * (https or localhost).
   */
  static async initialize(params: InitializeParams = {}): Promise<{ wallet: ShieldedWallet; mnemonic: string | undefined }> {
    const options = params.options ?? {};
    // Refused here, before a wallet is opened that a failed start would leave open.
    if (options.sync !== false && options.syncIntervalMs !== undefined && !(options.syncIntervalMs >= 250 && options.syncIntervalMs <= MAX_TIMER_MS)) {
      throw new TypeError(`options.syncIntervalMs is at least 250 and at most ${MAX_TIMER_MS}`);
    }
    const sdk = await connect(options);
    const words = params.mnemonicOrSeed?.trim().split(/\s+/).join(" ");
    // Read and decided under the wallet's lock and the storage's, so another
    // tab cannot replace the wallet between the look and the open.
    const { wallet, mnemonic } = await sdk.initializeWallet(words, { replace: params.replace === true, create: params.create });
    const syncs = options.sync !== false;
    const made = new ShieldedWallet(sdk, wallet, syncs);
    if (syncs) wallet.start({ intervalMs: options.syncIntervalMs });
    return { wallet: made, mnemonic };
  }

  /**
   * The hash of the wallet module build `options.source` serves now, for
   * `options.moduleHash`. It says what is served, not that it is good: pin a
   * build you have reason to trust, and change the pin when the network
   * moves to a new build.
   */
  static getModuleHash(options: Pick<WalletOptions, "source"> = {}): Promise<string> {
    return servedModuleHash(options.source);
  }

  /** Whether a wallet is stored here. */
  static async exists(options: WalletOptions = {}): Promise<boolean> {
    return (await connect(options)).hasWallet();
  }

  /**
   * Remove the wallet stored here. Its coins are lost for good unless its
   * 12 words (with a backup made) or an exported keyfile are kept. The
   * wallet must not be open: `cleanup` it first, or this throws
   * `WalletInUseError`.
   */
  static async remove(options: WalletOptions = {}): Promise<void> {
    await (await connect(options)).deleteWallet();
  }

  /**
   * Store a keyfile from {@link exportKeyfile}; `initialize` opens it then.
   * Whatever is stored under this name, a wallet or a keyfile this version
   * cannot read, is replaced only with `replace`, and must not be open.
   * Refused if the storage keeps the wallet under another name; imports and
   * restores under other names take turns with it, so two made together
   * cannot both store it.
   */
  static async importKeyfile(keyfile: Uint8Array, options: WalletOptions = {}, { replace = false }: { replace?: boolean } = {}): Promise<void> {
    await (await connect(options)).importKeyfile(keyfile, { replace });
  }

  // A call on the wallet, refused once `cleanup` was called; what spends is
  // refused as a `PaymentError` that made nothing.
  #use<T>(call: () => Promise<T>, spends = false): Promise<T> {
    if (this.#cleanup) return Promise.reject(spends ? paymentError(new Error("the wallet is closed"), "not-made") : new Error("the wallet is closed"));
    return call();
  }

  #toTransfer = (t: Transfer): WalletTransfer => ({
    id: String(t.id),
    transferDirection: t.direction === "sent" ? "OUTGOING" : "INCOMING",
    totalValue: t.amount,
    status: STATUS[t.confirmation],
    delivery: delivery(t),
    createdTime: t.timestamp == null ? undefined : new Date(t.timestamp * 1000),
    address: t.counterparty,
    coin: t.coin,
    txid: t.txid ?? undefined,
    contactId: t.payee ?? undefined,
    payerCard: t.payer_card ?? undefined,
    withdrawal: this.#wallet.withdrawalOf(t),
    lightning: lightningOf(t),
  });

  #emit(event: string, ...args: unknown[]): void {
    if (!this.#open) return;
    for (const listener of this.#listeners.get(event) ?? []) {
      try {
        // An async listener's failure is its own: left unhandled, it would end a Node process.
        const returned: unknown = listener(...args);
        if (returned instanceof Promise) returned.catch((e) => console.error(e));
      } catch (e) {
        console.error(e);
      }
    }
  }

  /** Call `listener` on every `event` ({@link ShieldedWalletEvent}). */
  on<E extends keyof ShieldedWalletEvents>(event: E, listener: ShieldedWalletEvents[E]): this {
    let listeners = this.#listeners.get(event);
    if (!listeners) this.#listeners.set(event, (listeners = new Set()));
    listeners.add(listener);
    return this;
  }

  off<E extends keyof ShieldedWalletEvents>(event: E, listener: ShieldedWalletEvents[E]): this {
    this.#listeners.get(event)?.delete(listener);
    return this;
  }

  /** The balance in sats: transfers received and confirmed, less those made. */
  getBalance(): Promise<{ balance: bigint }> {
    return this.#use(async () => ({ balance: BigInt(await this.#wallet.balance()) }));
  }

  /**
   * The wallet's address, for any amount, as the text a payer needs
   * (`scsv1…`, `tscsv1…` or `rscsv1…`). The address is the same every time;
   * the text is signed anew at each call and differs, so compare
   * `parseInvoice(text).address`, never two texts. Payments to it cannot be
   * told apart, and anyone given it can see they pay the same wallet: for a
   * payment you expect, hand out {@link createInvoice}.
   */
  getAddress(): Promise<string> {
    return this.#use(() => this.#wallet.staticRequest());
  }

  /** The wallet's identity, hex: the same on every device holding this wallet. */
  getIdentity(): Promise<string> {
    return this.#use(() => this.#wallet.identity());
  }

  /** The 12 backup words. Never log or send them. */
  getMnemonic(): Promise<string | undefined> {
    return this.#use(async () => (await this.#wallet.mnemonic()) ?? undefined);
  }

  /**
   * An invoice on a fresh address: hand `invoice.encodedInvoice` to the
   * payer. Each invoice has an address of its own, so make one per payment
   * you expect; {@link getInvoiceStatus} and {@link waitForInvoice} then say
   * whether that one was paid.
   */
  async createInvoice(params: { amountSats?: number | bigint; memo?: string } = {}): Promise<WalletInvoice> {
    const encodedInvoice = await this.#use(() => this.#wallet.createRequest({ amount: params.amountSats, memo: params.memo }));
    const { address, amount } = this.#sdk.parseRequest(encodedInvoice);
    return { invoice: { encodedInvoice, address, amountSats: amount ?? undefined, memo: params.memo } };
  }

  /**
   * What one of this wallet's invoices (or its address) has received. It
   * goes by the invoice's address: invoices on one address, as bills written
   * on the wallet's own address are, share what it received.
   * `receivedSats` can exceed the invoice's amount, when it was paid more
   * than once. Throws for another wallet's invoice.
   */
  async getInvoiceStatus(encodedInvoice: string): Promise<InvoiceStatus> {
    // Whose it is and what it received, in one call: one accepted before `cleanup` is answered.
    const status = await this.#use(() => this.#wallet.ownRequestStatus(encodedInvoice));
    if (status === null) throw new Error("this is not an invoice of this wallet");
    return invoiceStatus(status);
  }

  async #invoiceStatus(encodedInvoice: string): Promise<InvoiceStatus> {
    return invoiceStatus(await this.#wallet.requestStatus(encodedInvoice));
  }

  /**
   * Resolves once an invoice of this wallet has received, in confirmed
   * transfers, what is waited for:
   *
   * - `minSats` given: that much in all, counting what it had received
   *   before the call. So a server that starts again and waits again on its
   *   open orders is told at once of those paid while it was down.
   * - otherwise, an invoice that names an amount: that amount (`PAID`), also
   *   at once if it was paid already;
   * - otherwise, an invoice without an amount (the address included):
   *   anything more than it had received at the call.
   *
   * A bill with an amount written on the wallet's own address
   * (`couriers.withTerms(await getAddress(), { amount })`) is refused
   * without `minSats`: every payment to that address is every such bill's,
   * so one payment would end the wait of each, and a shop would fulfil
   * several orders for it. Bill with {@link createInvoice}, whose invoice
   * has an address of its own.
   *
   * `transferIds` in the result are the transfers the address received: one
   * wait can end on several that arrived together, so go by the ids.
   *
   * Rejects if `timeoutMs` passes first (0: if it is not so already), if
   * the invoice is not this wallet's, or when the wallet is cleaned up.
   * `timeoutMs` may be any finite number of milliseconds, however long.
   * Without one the wait has no end (omit it: `Infinity` is refused): give
   * one for an invoice that may never be paid.
   */
  async waitForInvoice(encodedInvoice: string, options: { timeoutMs?: number; minSats?: number | bigint } = {}): Promise<InvoiceStatus> {
    if (this.#cleanup) throw new Error("the wallet is closed");
    const { address, amountSats } = this.parseInvoice(encodedInvoice);
    // A wait for nothing would end at once, as if paid.
    if (amountSats === 0) throw new TypeError("this invoice asks for 0 sats: it cannot tell a payment");
    const wanted = options.minSats === undefined ? undefined : atLeastOne(options.minSats);
    // Read as the call is made.
    const timeoutMs = options.timeoutMs;
    if (timeoutMs !== undefined && !(typeof timeoutMs === "number" && Number.isFinite(timeoutMs) && timeoutMs >= 0)) {
      throw new TypeError("timeoutMs is a finite number of milliseconds, 0 or more: omit it to wait without end");
    }
    let had: bigint | undefined;
    // Coins credited to the address from this call on, until the first look
    // at it: listened for before anything is awaited, so that one credited
    // while the invoice is looked up counts as arriving after the call.
    let early = 0n;
    let closed = false;
    // Set once the wait has begun.
    let check: (() => void) | undefined;
    let close: (() => void) | undefined;
    const stops = [
      // Only a transfer to this invoice's address can change what it has
      // received: a wallet with many open invoices looks at one per coin.
      this.#wallet.on("coin_received", (e) => {
        if (e.transfer.counterparty !== address) return;
        if (had === undefined) early += BigInt(e.transfer.amount);
        check?.();
      }),
      this.#wallet.on("closed", () => {
        closed = true;
        close?.();
      }),
    ];
    try {
      if (!(await this.#wallet.owns(encodedInvoice))) throw new Error("this is not an invoice of this wallet");
      // What an address received is all that is known of an invoice. One made
      // by `createInvoice` has an address of its own, so what that received
      // paid this invoice. The wallet's own address is every bill's that was
      // written on it: a payment there cannot be told to be this bill's.
      const shared = address === (await (this.#address ??= this.#wallet.address()));
      if (shared && amountSats !== undefined && wanted === undefined) {
        throw new TypeError(
          "a bill on the wallet's own address cannot tell its payment from another bill's on it: make one with createInvoice, which has an address of its own (or pass minSats)",
        );
      }
      if (closed) throw new Error("the wallet was cleaned up");
    } catch (e) {
      stops.forEach((off) => off());
      throw e;
    }
    return new Promise((resolve, reject) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      let deadline = Infinity;
      let settled = false;
      const settle = (finish: () => void) => {
        settled = true;
        stops.forEach((off) => off());
        clearTimeout(timer);
        finish();
      };
      const expire = () => settle(() => reject(new Error("the invoice was not paid in time")));
      const look = () =>
        this.#received()
          .then((received) => {
            if (settled) return;
            if (Date.now() >= deadline) return expire();
            const now = received.get(address) ?? 0n;
            had ??= now - early;
            const enough = wanted !== undefined ? now >= wanted : amountSats === undefined ? now > had : now >= BigInt(amountSats);
            if (!enough) return;
            // What is reported is the wallet's own account of the invoice.
            return this.#invoiceStatus(encodedInvoice).then((status) => void (settled || settle(() => resolve(status))));
          })
          .catch((error) => void (settled || settle(() => reject(error))));
      check = () => void look();
      close = () => settled || settle(() => reject(new Error("the wallet was cleaned up")));
      // The time runs from the first look, so that 0 means "is it so now".
      void look().then(() => {
        if (settled || timeoutMs === undefined) return;
        // A timer holds at most MAX_TIMER_MS, and a longer one would fire at
        // once: a longer wait is timed in parts, each to the deadline by the
        // clock, since a timer may fire late (after the machine slept).
        deadline = Date.now() + timeoutMs;
        const arm = () => {
          const left = deadline - Date.now();
          if (left <= 0) return expire();
          timer = setTimeout(() => settled || arm(), Math.min(left, MAX_TIMER_MS));
        };
        arm();
      });
    });
  }

  // What each address has received in confirmed transfers. One reading of
  // the history answers everyone who asks while it is under way: a shop
  // waiting on hundreds of invoices reads it once, not once for each.
  // Summed as bigints: a total past 2^53 sats would not be exact as a number.
  #received(): Promise<Map<string, bigint>> {
    this.#reading ??= this.#wallet
      .history()
      .then((history) => {
        const received = new Map<string, bigint>();
        for (const t of history) {
          if (t.direction === "received") received.set(t.counterparty, (received.get(t.counterparty) ?? 0n) + BigInt(t.amount));
        }
        return received;
      })
      .finally(() => {
        this.#reading = null;
      });
    return this.#reading;
  }

  /**
   * Read an address or invoice, or the one a pay link ({@link getPayLink})
   * carries, and check its signature. Throws if it is not one for this
   * network.
   */
  parseInvoice(encodedInvoice: string): ParsedInvoice {
    const parsed = this.#sdk.parseRequest(encodedInvoice);
    return {
      address: parsed.address,
      amountSats: parsed.amount ?? undefined,
      memo: parsed.memo ?? undefined,
      courier: parsed.courier ?? undefined,
    };
  }

  /**
   * A link that opens the network's wallet app with an invoice ready to pay,
   * for a button or a QR code: the visitor pays from the wallet they have.
   */
  getPayLink(encodedInvoice: string): string {
    return this.#sdk.payLink(encodedInvoice);
  }

  /**
   * Transfer sats to an address or invoice. Resolves once the transfer is
   * published, with `status: "PUBLISHED"`: it is settled when its block
   * lands, a few seconds later (`transfer:confirmed`, then `status:
   * "CONFIRMED"`). `delivery` moves on its own and is usually `ANNOUNCED`
   * already when the call returns. The account makes one transaction per
   * block, so transfers and gifts take turns: one asked for while another
   * awaits its block waits for it, up to two minutes. Throws a
   * {@link PaymentError}: `paymentOutcome` says whether the money moved.
   */
  async transfer(params: TransferParams): Promise<WalletTransfer> {
    return (await this.batchTransfer([params]))[0];
  }

  /**
   * Several transfers in one transaction, which a block takes together.
   * All of them are made or none: one intent paid earlier refuses the whole
   * call (`paid-before`, with `paidIntents`).
   */
  async batchTransfer(params: TransferParams[]): Promise<WalletTransfer[]> {
    if (this.#cleanup) throw paymentError(new Error("the wallet is closed"), "not-made");
    // What is wrong with the call itself is said at once, before its turn.
    const refuse = (message: string) => paymentError(new TypeError(message), "not-made");
    if (!Array.isArray(params)) throw refuse("a transfer is an object of parameters");
    // Every index, holes too: `some` and `map` skip a hole of a sparse array.
    for (let i = 0; i < params.length; i++) {
      const p = params[i];
      if (p === null || typeof p !== "object") throw refuse("a transfer is an object of parameters");
    }
    // Read once, as the call is made: what is checked is what is paid, even
    // if the caller changes its objects before the transfer's turn.
    let taken: TransferParams[];
    try {
      taken = params.map((p) => ({
        receiverAddress: p.receiverAddress,
        amountSats: p.amountSats,
        intent: p.intent,
        tell: p.tell,
        attachCard: p.attachCard,
        requireUnpaid: p.requireUnpaid,
        listed: p.listed === undefined ? undefined : structuredClone(p.listed),
      }));
    } catch (e) {
      throw paymentError(e, "not-made");
    }
    if (taken.length === 0) return [];
    for (const p of taken) {
      if (typeof p.receiverAddress !== "string") throw refuse("receiverAddress is the receiver's address or invoice, as text");
      if (p.intent !== undefined && typeof p.intent !== "string") throw refuse("intent is a text of your own, at most 128 bytes");
    }
    const once = (values: (string | undefined)[]) => new Set(values).size === values.length;
    if (!once(taken.flatMap((p) => p.intent ?? []))) throw refuse("two transfers of one call have the same intent");
    // By the address paid, not the text: one request has many texts (with a
    // prefix, in capitals, in a pay link, each `getAddress()` signed anew).
    let addresses: string[];
    try {
      addresses = taken.map((p) => this.#sdk.parseRequest(p.receiverAddress).address);
    } catch (e) {
      throw paymentError(e, "not-made");
    }
    if (!once(addresses)) throw refuse("two transfers of one call go to the same address: name it once");
    return this.#spend(async () => {
      const paid = await this.#wallet.pay(
        taken.map((p) => ({
          to: p.receiverAddress,
          amount: p.amountSats,
          intent: p.intent,
          tell: p.tell,
          attachCard: p.attachCard,
          requireUnpaid: p.requireUnpaid,
          listed: p.listed,
        })),
      );
      // The money moved: what follows must not read as a failed transfer.
      if (paid.transfers.length !== paid.ids.length) {
        throw Object.assign(new Error("the transfer was made, but could not be read back from the history"), {
          paymentOutcome: "made",
          paymentIds: paid.ids,
        });
      }
      return paid.transfers.map(this.#toTransfer);
    });
  }

  // What spends from the wallet takes turns: the account makes one
  // transaction per block, so the next waits for the last one's block. What
  // it throws is a `PaymentError`.
  #spend<T>(make: () => Promise<T>): Promise<T> {
    if (this.#cleanup) return Promise.reject(paymentError(new Error("the wallet is closed"), "not-made"));
    const run = this.#transfers.then(async () => {
      try {
        // Only the background sync brings the last transfer's block in.
        for (const until = Date.now() + 120_000; this.#syncs && (await this.#wallet.steps.ratchetPending()); ) {
          if (Date.now() >= until) {
            throw new Error(
              this.#wallet.publishPaused
                ? "the previous transfer is not published: the publisher refuses transactions for want of storage, and is asked again once a minute"
                : "the previous transfer has not confirmed yet: try again",
            );
          }
          await new Promise((resolve) => setTimeout(resolve, 500));
        }
      } catch (e) {
        // Nothing was asked of the wallet yet.
        throw paymentError(e, "not-made");
      }
      try {
        return await make();
      } catch (e) {
        throw paymentError(e);
      }
    });
    this.#transfers = run.catch(() => {});
    return run;
  }

  /**
   * Withdraw to a Bitcoin address through the network's bridge, where
   * {@link withdrawals}`.getStatus()` says it has one. Resolves once the
   * withdrawal's transfer is published. The bridge pays the address the
   * amount less its network fee once it holds the withdrawal's claim and
   * the transfer's block has its confirmations: the background sync sends
   * the claim until the bridge has it, and `withdrawal:updated` follows it
   * to `PAYOUT_RECORDED`. A withdrawal takes its turn among the transfers.
   *
   * At a bridge with a post gate it needs a token: with none kept it throws
   * with `noTokens`, and `withdrawals.unlock(post)` comes first. A token the
   * bridge refuses as spent or not its own is spent here too and passed
   * over for the next, before anything is spent; when none is left the call
   * throws with `noTokens`. Throws a
   * {@link PaymentError}: `paymentOutcome` says whether the money moved, and
   * a failure after it did names the transfer (`withdrawalId`), which the
   * sync then finishes. `paymentInterrupted` says an earlier payment was cut
   * short after it was signed and still stands: look at the transfers
   * before withdrawing again.
   */
  withdraw(params: WithdrawParams): Promise<Withdrawal> {
    return this.#spend(() =>
      this.#wallet.withdraw(params.onchainAddress, params.amountSats, { reuseAddress: params.reuseAddress }),
    );
  }

  /**
   * What the bridge would take from a withdrawal as its network fee, and
   * about what the address would receive. Throws, with the reason, for an
   * address or an amount the bridge does not pay. Unlike Spark's, the quote
   * is not handed back to {@link withdraw}, and it fixes nothing: the fee is
   * the bridge's when it pays.
   */
  getWithdrawalFeeQuote(params: { amountSats: number | bigint; withdrawalAddress: string }): Promise<WithdrawalFeeQuote> {
    return this.#use(() => this.#wallet.withdrawalFeeQuote(params.withdrawalAddress, params.amountSats));
  }

  /**
   * Pay a BOLT11 invoice through the network's Lightning payout service.
   * The payee receives the invoice's amount (`amountSatsToSend` for one
   * that names none); the wallet transfers that plus `maxFeeSats` to the
   * service, which pays the invoice within seconds of holding the transfer
   * and sends back what the route did not take of the fee, or all of it
   * once Lightning has kept failing (`lightning.getTerms()` says for how
   * long). Resolves once the transfer is published; `lightning:updated`
   * follows the payment to `PAID` or `REFUNDED`. The service holds the coins
   * in between and is trusted with them.
   *
   * Throws a {@link PaymentError}. After `made` the payment stands and the
   * sync finishes it: do not pay it again. After `unknown`, do not pay
   * under a new `intent`: calling again with the same invoice and amount,
   * or the same `intent`, is answered with the payment this one made, if it
   * made one (`recovered`); for one asked without an intent, a call under
   * a new `intent`, or for another amount, is refused (`earlierIntent`)
   * while that payment is remembered unheard (until a day after it is paid
   * or refunded), unless asked under its `earlierIntent`, which answers
   * with it, or `lightning.forgetAttempt` lets it go.
   * `paymentInterrupted` says that nothing was made now and
   * that an earlier payment, cut short after it was signed, still stands:
   * look at `lightning.list()` before paying again, since the wallet
   * refuses for that once only.
   */
  payLightningInvoice(params: PayLightningParams): Promise<LightningSend> {
    return this.#spend(() =>
      this.#wallet.payLightning({
        invoice: params.invoice,
        amountSats: params.amountSatsToSend,
        maxFeeSats: params.maxFeeSats,
        intent: params.intent,
      }),
    );
  }

  /**
   * The routing fee cap the payout service quotes for an invoice, in sats,
   * to show the payer and pass as `maxFeeSats`. `encodedInvoice` may also be
   * a Lightning address; `amountSats` is what the payee is to receive, for
   * an address and for an invoice that names no amount. The service reads
   * such an amount as a total the fee comes out of, so it refuses one
   * within a fee of its minimum. Throws, with the service's reason, when it
   * has no route or does not pay the amount.
   */
  getLightningSendFeeEstimate(params: { encodedInvoice: string; amountSats?: number | bigint }): Promise<number> {
    return this.#use(() => this.#wallet.lightningFeeQuote(params.encodedInvoice, params.amountSats));
  }

  /** A Lightning payment by its id, as last recorded. */
  getLightningSendRequest(id: string): Promise<LightningPayment | undefined> {
    return this.#use(() => this.#wallet.lightning.get(id));
  }

  /** The wallet's transfers, newest first. `offset` in the result is where the next page starts. */
  async getTransfers(limit = 20, offset = 0): Promise<{ transfers: WalletTransfer[]; offset: number }> {
    if (!Number.isSafeInteger(limit) || limit < 0 || !Number.isSafeInteger(offset) || offset < 0) {
      throw new TypeError("limit and offset are whole numbers, 0 or more");
    }
    const transfers = (await this.#use(() => this.#wallet.history())).slice(offset, offset + limit).map(this.#toTransfer);
    return { transfers, offset: offset + transfers.length };
  }

  /** One transfer by its id; `undefined` if the wallet has none with it. */
  async getTransfer(id: string): Promise<WalletTransfer | undefined> {
    const number = transferId(id);
    const found = (await this.#use(() => this.#wallet.history())).find((t) => t.id === number);
    return found && this.#toTransfer(found);
  }

  /** Transfers handed to this wallet whose block has not landed: not yet in the balance. */
  async getPendingTransfers(): Promise<PendingTransfer[]> {
    return (await this.#use(() => this.#wallet.incoming())).map(toPending);
  }

  /**
   * A confirmed transfer's proof as text, to hand to its receiver, who
   * passes it to {@link claimProof}: the way a transfer to an address that
   * names no courier arrives. For such a transfer the call records the
   * proof as handed over (`delivery: "DELIVERED"`), so call it when you do
   * hand it over, not to look.
   */
  async getTransferProof(id: string): Promise<string> {
    return this.#use(() => this.#wallet.proof(transferId(id)));
  }

  /**
   * Credit a transfer from the proof its sender handed over. `claimed` is
   * what was credited now; `rejected` counts proofs refused as invalid or
   * not for this wallet, and `deferred` those kept for later.
   */
  async claimProof(proof: string): Promise<{ claimed: WalletTransfer[]; rejected: number; deferred: number }> {
    // The module takes no proof while a transfer of this wallet awaits its block: it waits its turn as one.
    const result = await this.#spend(() => this.#wallet.receive(proof));
    return {
      claimed: result.received.map((received) => this.#toTransfer(received.transfer)),
      rejected: result.rejected,
      deferred: result.deferred,
    };
  }

  /**
   * Demo issuance: credit `amountSats` out of thin air. The coins are
   * unbacked; for development and test networks.
   */
  mint(amountSats: number | bigint): Promise<{ balance: bigint }> {
    return this.#use(async () => ({ balance: BigInt(await this.#wallet.mint(amountSats)) }), true);
  }

  /** One round of the background work now, besides the ones that run by themselves. */
  sync(): Promise<void> {
    return this.#use(() => this.#wallet.sync());
  }

  /** The whole wallet, seed included, as bytes for {@link ShieldedWallet.importKeyfile}. Keep it secret. */
  exportKeyfile(): Promise<Uint8Array> {
    return this.#use(() => this.#wallet.exportKeyfile());
  }

  /** The block-explorer page of a transfer's Bitcoin transaction, once known. */
  async getExplorerUrl(id: string): Promise<string | undefined> {
    return (await this.#use(() => this.#wallet.explorerUrl(transferId(id)))) ?? undefined;
  }

  /** The publisher's status: a cheap check that the network is reachable. */
  getPublisherStatus(): Promise<PublisherStatus> {
    return this.#use(() => this.#wallet.status());
  }

  /**
   * Stop the background sync and let go of the wallet, once the calls
   * already made have finished. Every call on the wallet made once
   * `cleanup` is called is refused at once, a transfer, gift or mint as a
   * `PaymentError` that made nothing. No event is raised after it.
   */
  cleanup(): Promise<void> {
    this.#cleanup ??= (async () => {
      // A transfer already asked for may still be waiting for its turn.
      await this.#transfers;
      await this.#wallet.close();
      this.#open = false;
    })();
    return this.#cleanup;
  }
}

function invoiceStatus(status: RequestStatus): InvoiceStatus {
  return {
    status: status.status === "paid" ? "PAID" : status.status === "partly_paid" ? "PARTLY_PAID" : "OPEN",
    receivedSats: BigInt(status.received),
    pendingSats: BigInt(status.pending),
    transferIds: status.payments.map((payment) => String(payment.id)),
  };
}
