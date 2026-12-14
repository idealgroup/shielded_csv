import type { ShieldedWallet as Wallet, WalletOptions } from "./index.js";

export * from "./index.js";

export interface NodeWalletOptions extends Omit<WalletOptions, "storage" | "module"> {
  /**
   * The wallets' directory: their keyfiles (`storage.<generation>.json`,
   * the seeds included) and the pinned builds of the wallet module already checked.
   * Created if missing; refused unless it belongs to this process's user
   * and no one else may write in it. Keep it private and backed up. While
   * a wallet of it is open (or a static call runs) no other process, nor
   * another worker thread, may use it, and a process uses one directory.
   * `name` tells the wallets in it apart.
   */
  dir: string;
  /**
   * Where the wallet module comes from: a URL serving `manifest.json` and
   * the files it names (the default host if omitted), or a local copy of
   * that directory.
   *
   * The module runs on the server with all of its rights. So a URL of
   * another machine needs `moduleHash`, which names the build to run, and
   * plain `http:` is refused but to this machine (`localhost`,
   * `127.0.0.0/8`, `[::1]`). A pinned build is kept in `dir` once checked,
   * and later starts run it from there, checked again, without the host.
   * A local directory or a URL of this machine runs what it holds at each
   * start, unless `moduleHash` is given.
   */
  source?: string;
}

/**
 * `ShieldedWallet` for Node.js (22 or newer): the same wallet as in a
 * browser, kept in `options.dir`. A process holds one directory, and any
 * number of its wallets by `options.name`.
 *
 * ```js
 * import { ShieldedWallet } from "shielded-csv-wallet-sdk/node";
 *
 * const moduleHash = "…"; // ShieldedWallet.getModuleHash() of a build you trust
 * const { wallet, mnemonic } = await ShieldedWallet.initialize({ options: { dir: "./wallet", moduleHash } });
 * const { invoice } = await wallet.createInvoice({ amountSats: 5, memo: "Order 17" });
 * await wallet.waitForInvoice(invoice.encodedInvoice);
 * ```
 */
export type ShieldedWallet = Wallet;
export declare const ShieldedWallet: {
  /** The hash of the build `options.source` serves now, for `options.moduleHash`. */
  getModuleHash(options?: { source?: string }): Promise<string>;
  /**
   * As in the browser entry. Throws `WalletInUseError` also when another
   * process, or another thread of this one, has a wallet of the directory
   * open. The directory is held until the last of this process's wallets in
   * it is cleaned up.
   */
  initialize(params: {
    mnemonicOrSeed?: string;
    replace?: boolean;
    create?: boolean;
    options: NodeWalletOptions;
  }): Promise<{ wallet: Wallet; mnemonic: string | undefined }>;
  exists(options: NodeWalletOptions): Promise<boolean>;
  remove(options: NodeWalletOptions): Promise<void>;
  importKeyfile(keyfile: Uint8Array, options: NodeWalletOptions, extra?: { replace?: boolean }): Promise<void>;
};

/** @internal For the tests: a directory's storage. */
export declare function _storage(dir: string, options?: { staleMs?: number }): {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
  reload(): void;
};
