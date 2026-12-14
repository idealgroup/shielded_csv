import type { ShieldedWallet as Wallet, WalletOptions } from "./index.js";

export * from "./index.js";

export interface NodeWalletOptions extends Omit<WalletOptions, "storage" | "module"> {
  /**
   * The wallets' directory: their keyfiles (`storage.json`, the seeds
   * included) and a copy of the wallet module. Created if missing. Keep it
   * private and backed up; one process may use it at a time, and a process
   * uses one directory. `name` tells the wallets in it apart.
   */
  dir: string;
  /**
   * Where the wallet module comes from: a URL serving `manifest.json` and
   * the files it names (the default host if omitted), or a local copy of
   * that directory.
   *
   * From a URL the module is fetched at every start, so the server runs
   * whatever that host serves then, unless `moduleHash` names the build to
   * run; a directory you copied is checked against it the same way.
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
 * const { wallet, mnemonic } = await ShieldedWallet.initialize({ options: { dir: "./wallet" } });
 * const { invoice } = await wallet.createInvoice({ amountSats: 5, memo: "Order 17" });
 * await wallet.waitForInvoice(invoice.encodedInvoice);
 * ```
 */
export type ShieldedWallet = Wallet;
export declare const ShieldedWallet: {
  /** The hash of the build `options.source` serves now, for `options.moduleHash`. */
  getModuleHash(options?: { source?: string }): Promise<string>;
  initialize(params: {
    mnemonicOrSeed?: string;
    options: NodeWalletOptions;
  }): Promise<{ wallet: Wallet; mnemonic: string | undefined }>;
  exists(options: NodeWalletOptions): Promise<boolean>;
  remove(options: NodeWalletOptions): Promise<void>;
  importKeyfile(keyfile: Uint8Array, options: NodeWalletOptions): Promise<void>;
};

/** @internal For the tests: a directory's storage, over its `storage.json`. */
export declare function _storage(file: string): {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
};
