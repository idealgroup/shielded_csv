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
import { connect, servedModuleHash } from "./engine.js";
import type {
  ConnectOptions,
  Contacts,
  Couriers,
  Gifts,
  GiftStatus,
  NetworkConfig,
  PaymentError,
  PublisherStatus,
  Recipient,
  Sdk,
  Steps,
  Transfer,
  Wallet,
} from "./engine.js";

export { DEFAULT_SOURCE, WalletInUseError } from "./engine.js";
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
  NetworkConfig,
  PaymentError,
  Published,
  PublisherStatus,
  RatchetResult,
  ReceivedRequest,
  SentRequest,
  Steps,
  WalletStorage,
} from "./engine.js";

/** The wallet's events, for {@link ShieldedWallet.on}. */
export const ShieldedWalletEvent = {
  /** `(transferId, newBalance)`: an incoming transfer was credited. */
  TransferClaimed: "transfer:claimed",
  /** `(transferId, newBalance)`: an outgoing transfer's block landed. */
  TransferConfirmed: "transfer:confirmed",
  /** `(transferId)`: an outgoing transfer's proof reached the receiver's courier. */
  TransferDelivered: "transfer:delivered",
  /** `(newBalance)`: the balance changed. */
  BalanceUpdated: "balance:updated",
  /** `()`: contacts, introductions or the requests between contacts changed. */
  MailArrived: "mail:arrived",
  /** `(step, error)`: a step of the background sync failed; the next round tries it again. */
  SyncError: "sync:error",
} as const;

/** What a listener of each event is called with. */
export interface ShieldedWalletEvents {
  "transfer:claimed": (transferId: string, newBalance: bigint) => void;
  "transfer:confirmed": (transferId: string, newBalance: bigint) => void;
  "transfer:delivered": (transferId: string) => void;
  "balance:updated": (newBalance: bigint) => void;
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
  /** With a mnemonic: put its wallet in place of another one stored here. Off by default. */
  replace?: boolean;
  /**
   * Run the background sync (confirm, deliver, receive, back up), every
   * `syncIntervalMs` (4000). On by default; turn it off only to drive the
   * wallet yourself with {@link ShieldedWallet.steps}.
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
  options?: WalletOptions;
}

/** A transfer in the wallet's history. */
export interface WalletTransfer {
  id: string;
  transferDirection: "INCOMING" | "OUTGOING";
  /** In sats. */
  totalValue: number;
  /**
   * `PENDING`: made, not yet published. `PUBLISHED`: with the publisher.
   * `L2_CONFIRMED` / `CONFIRMED`: in the ledger. `DELIVERED`: its proof
   * reached the receiver's courier. `DELIVERY_FAILED`: the courier refused
   * it; the sync tries again.
   */
  status: "PENDING" | "PUBLISHED" | "L2_CONFIRMED" | "CONFIRMED" | "DELIVERED" | "DELIVERY_FAILED";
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
}

export interface TransferParams {
  /** The receiver's address or invoice (`scsv1…`, `tscsv1…`, `rscsv1…`). */
  receiverAddress: string;
  /** Required unless the invoice names an amount; must equal it if it does. */
  amountSats?: number;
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
  receivedSats: number;
  /** Handed over, its block not landed yet. */
  pendingSats: number;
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
  delivered: "DELIVERED",
  delivery_failed: "DELIVERY_FAILED",
} as const;

function toTransfer(t: Transfer): WalletTransfer {
  return {
    id: String(t.id),
    transferDirection: t.direction === "sent" ? "OUTGOING" : "INCOMING",
    totalValue: t.amount,
    status: STATUS[t.status],
    createdTime: t.timestamp == null ? undefined : new Date(t.timestamp * 1000),
    address: t.counterparty,
    coin: t.coin,
    txid: t.txid ?? undefined,
    contactId: t.payee ?? undefined,
    payerCard: t.payer_card ?? undefined,
  };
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
  #balance: bigint | undefined;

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

  private constructor(sdk: Sdk, wallet: Wallet, syncs: boolean) {
    this.#sdk = sdk;
    this.#wallet = wallet;
    this.#syncs = syncs;
    this.network = sdk.network;
    this.contacts = wallet.contacts;
    this.couriers = wallet.couriers;
    this.steps = wallet.steps;
    this.gifts = {
      ...wallet.gifts,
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
    wallet.on("balance_update", (e) => this.#emit("balance:updated", (this.#balance = BigInt(e.balance))));
    wallet.on("mail_arrived", () => this.#emit("mail:arrived"));
    wallet.on("sync_error", (e) => this.#emit("sync:error", e.step, e.error));
  }

  /**
   * Open the wallet kept here, or make a new one, or bring one back from its
   * 12 words.
   *
   * - No `mnemonicOrSeed`: the stored wallet is opened; if there is none, a
   *   new one is made and its words are returned as `mnemonic`. Show them to
   *   the owner once: with them the wallet can be brought back.
   * - With `mnemonicOrSeed`: the stored wallet is opened if it is that one.
   *   Otherwise the wallet is restored from its encrypted backup at the
   *   network's courier, which must exist: unlike Spark, the words alone do
   *   not rebuild a wallet, since its coins are kept by the wallet itself.
   *   Whatever is stored here, another wallet or a keyfile this version
   *   cannot read, is replaced only with `options.replace`.
   *
   * Throws `WalletInUseError` if that wallet (`options.name`) is open
   * already, here or in another tab. In a page it needs a secure context
   * (https or localhost).
   */
  static async initialize(params: InitializeParams = {}): Promise<{ wallet: ShieldedWallet; mnemonic: string | undefined }> {
    const options = params.options ?? {};
    const sdk = await connect(options);
    const words = params.mnemonicOrSeed?.trim().split(/\s+/).join(" ");
    let wallet: Wallet;
    let mnemonic: string | undefined;
    if (words === undefined) {
      if (sdk.hasWallet()) {
        wallet = await sdk.openWallet();
      } else {
        const created = await sdk.createWallet();
        wallet = created.wallet;
        mnemonic = created.mnemonic;
      }
    } else {
      const replace = options.replace === true;
      const stored = sdk.hasWallet() ? storedWords(sdk) : null;
      if (stored === words) {
        // The same words, but perhaps a wallet of another network: that one opens only if replaced.
        wallet = await sdk.openWallet().catch((e) => {
          if (!replace) throw e;
          return sdk.restoreWallet(words, { replace });
        });
      } else if (stored === undefined && !replace) {
        // The module would let a keyfile it cannot read go; a newer wallet's may be just that.
        throw new Error("a keyfile this version cannot read is stored here: pass options.replace to put the restored wallet in its place");
      } else {
        wallet = await sdk.restoreWallet(words, { replace });
      }
    }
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
   * 12 words (with a backup made) or an exported keyfile are kept.
   */
  static async remove(options: WalletOptions = {}): Promise<void> {
    await (await connect(options)).deleteWallet();
  }

  /** Store a keyfile from {@link exportKeyfile}; `initialize` opens it then. */
  static async importKeyfile(keyfile: Uint8Array, options: WalletOptions = {}): Promise<void> {
    await (await connect(options)).importKeyfile(keyfile, { replace: options.replace === true });
  }

  #emit(event: string, ...args: unknown[]): void {
    if (!this.#open) return;
    for (const listener of this.#listeners.get(event) ?? []) {
      try {
        listener(...args);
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
  async getBalance(): Promise<{ balance: bigint }> {
    return { balance: BigInt(await this.#wallet.balance()) };
  }

  /**
   * The wallet's address: the same every time, for any amount. Payments to
   * it cannot be told apart, and anyone given it can see they pay the same
   * wallet: for a payment you expect, hand out {@link createInvoice}.
   */
  getAddress(): Promise<string> {
    return this.#wallet.staticRequest();
  }

  /** The wallet's identity, hex: the same on every device holding this wallet. */
  getIdentity(): Promise<string> {
    return this.#wallet.identity();
  }

  /** The 12 backup words. Never log or send them. */
  async getMnemonic(): Promise<string | undefined> {
    return (await this.#wallet.mnemonic()) ?? undefined;
  }

  /**
   * An invoice on a fresh address: hand `invoice.encodedInvoice` to the
   * payer. Each invoice has an address of its own, so make one per payment
   * you expect; {@link getInvoiceStatus} and {@link waitForInvoice} then say
   * whether that one was paid.
   */
  async createInvoice(params: { amountSats?: number; memo?: string } = {}): Promise<WalletInvoice> {
    const encodedInvoice = await this.#wallet.createRequest({ amount: params.amountSats, memo: params.memo });
    const { address } = this.#sdk.parseRequest(encodedInvoice);
    return { invoice: { encodedInvoice, address, amountSats: params.amountSats, memo: params.memo } };
  }

  /** What one of this wallet's invoices (or its address) has received. Throws for another wallet's. */
  async getInvoiceStatus(encodedInvoice: string): Promise<InvoiceStatus> {
    if (!(await this.#wallet.owns(encodedInvoice))) throw new Error("this is not an invoice of this wallet");
    const status = await this.#wallet.requestStatus(encodedInvoice);
    return {
      status: status.status === "paid" ? "PAID" : status.status === "partly_paid" ? "PARTLY_PAID" : "OPEN",
      receivedSats: Number(status.received),
      pendingSats: Number(status.pending),
      transferIds: status.payments.map((payment) => String(payment.id)),
    };
  }

  /**
   * Resolves once an invoice of this wallet is paid in full and confirmed;
   * for one that names no amount (the address included), once anything more
   * than it had received at the call arrives. Rejects if `timeoutMs` passes
   * first or the wallet is cleaned up. A wait holds on until one of those:
   * give a timeout for an invoice that may never be paid.
   */
  waitForInvoice(encodedInvoice: string, options: { timeoutMs?: number } = {}): Promise<InvoiceStatus> {
    const open = this.parseInvoice(encodedInvoice).amountSats === undefined;
    let had: number | undefined;
    return new Promise((resolve, reject) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      const settle = (finish: () => void) => {
        stops.forEach((off) => off());
        clearTimeout(timer);
        finish();
      };
      const check = () =>
        this.getInvoiceStatus(encodedInvoice).then(
          (status) => {
            had ??= status.receivedSats;
            if (open ? status.receivedSats > had : status.status === "PAID") settle(() => resolve(status));
          },
          (error) => settle(() => reject(error)),
        );
      const stops = [
        this.#wallet.on("coin_received", check),
        this.#wallet.on("closed", () => settle(() => reject(new Error("the wallet was cleaned up")))),
      ];
      if (options.timeoutMs) timer = setTimeout(() => settle(() => reject(new Error("the invoice was not paid in time"))), options.timeoutMs);
      void check();
    });
  }

  /** Read an address or invoice and check its signature. Throws if it is not one for this network. */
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
   * published; it settles with the next block (`transfer:confirmed`). The
   * account makes one transaction per block, so transfers take turns: one
   * asked for while another awaits its block waits for it, up to two
   * minutes. Throws a {@link PaymentError}: `paymentOutcome` says whether
   * the money moved.
   */
  async transfer(params: TransferParams): Promise<WalletTransfer> {
    return (await this.batchTransfer([params]))[0];
  }

  /** Several transfers in one transaction, which a block takes together. */
  batchTransfer(params: TransferParams[]): Promise<WalletTransfer[]> {
    const run = this.#transfers.then(async () => {
      try {
        // Only the background sync brings the last transfer's block in.
        for (let waited = 0; this.#syncs && (await this.#wallet.steps.ratchetPending()); waited += 500) {
          if (waited >= 120_000) throw new Error("the previous transfer has not confirmed yet: try again");
          await new Promise((resolve) => setTimeout(resolve, 500));
        }
      } catch (e: any) {
        // Nothing was asked of the wallet yet.
        throw Object.assign(e instanceof Error ? e : new Error(String(e)), { paymentOutcome: "not-made" });
      }
      const paid = await this.#wallet.pay(
        params.map((p) => ({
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
      return paid.transfers.map(toTransfer);
    });
    this.#transfers = run.catch(() => {});
    return run;
  }

  /** The wallet's transfers, newest first. `offset` in the result is where the next page starts. */
  async getTransfers(limit = 20, offset = 0): Promise<{ transfers: WalletTransfer[]; offset: number }> {
    const transfers = (await this.#wallet.history()).slice(offset, offset + limit).map(toTransfer);
    return { transfers, offset: offset + transfers.length };
  }

  async getTransfer(id: string): Promise<WalletTransfer | undefined> {
    const number = transferId(id);
    const found = (await this.#wallet.history()).find((t) => t.id === number);
    return found && toTransfer(found);
  }

  /** Transfers handed to this wallet whose block has not landed: not yet in the balance. */
  async getPendingTransfers(): Promise<{ address: string; totalValue: number; createdTime: Date | undefined }[]> {
    return (await this.#wallet.incoming()).map((coin) => ({
      address: coin.address,
      totalValue: coin.amount,
      createdTime: coin.timestamp == null ? undefined : new Date(coin.timestamp * 1000),
    }));
  }

  /**
   * A confirmed transfer's proof as text, to hand to its receiver, who
   * passes it to {@link claimProof}: the way a transfer to an address that
   * names no courier arrives.
   */
  getTransferProof(id: string): Promise<string> {
    return this.#wallet.proof(transferId(id));
  }

  /**
   * Credit a transfer from the proof its sender handed over. `claimed` is
   * what was credited now; `rejected` counts proofs refused as invalid or
   * not for this wallet, and `deferred` those kept for later.
   */
  async claimProof(proof: string): Promise<{ claimed: WalletTransfer[]; rejected: number; deferred: number }> {
    const result = await this.#wallet.receive(proof);
    return {
      claimed: result.received.map((received) => toTransfer(received.transfer)),
      rejected: result.rejected,
      deferred: result.deferred,
    };
  }

  /**
   * Demo issuance: credit `amountSats` out of thin air. The coins are
   * unbacked; for development and test networks.
   */
  async mint(amountSats: number): Promise<{ balance: bigint }> {
    return { balance: BigInt(await this.#wallet.mint(amountSats)) };
  }

  /** One round of the background work now, besides the ones that run by themselves. */
  sync(): Promise<void> {
    return this.#wallet.sync();
  }

  /** The whole wallet, seed included, as bytes for {@link ShieldedWallet.importKeyfile}. Keep it secret. */
  exportKeyfile(): Promise<Uint8Array> {
    return this.#wallet.exportKeyfile();
  }

  /** The block-explorer page of a transfer's Bitcoin transaction, once known. */
  async getExplorerUrl(id: string): Promise<string | undefined> {
    return (await this.#wallet.explorerUrl(transferId(id))) ?? undefined;
  }

  /** The publisher's status: a cheap check that the network is reachable. */
  getPublisherStatus(): Promise<PublisherStatus> {
    return this.#wallet.status();
  }

  /**
   * Stop the background sync and let go of the wallet, once the calls
   * already made have finished. No event is raised after it.
   */
  async cleanup(): Promise<void> {
    await this.#wallet.close();
    this.#open = false;
  }
}

// The stored wallet's words; undefined when the stored keyfile cannot be read.
function storedWords(sdk: Sdk): string | null | undefined {
  try {
    return sdk.storedMnemonic();
  } catch {
    return undefined;
  }
}
