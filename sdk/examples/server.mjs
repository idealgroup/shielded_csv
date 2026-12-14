// A wallet on a server: node examples/server.mjs <wallet-dir>
//
// Makes an invoice, prints its pay link, and waits for the payment. The
// wallet (its seed included) lives in <wallet-dir>: keep that directory private.
import fs from "node:fs";
import path from "node:path";
import { ShieldedWallet } from "../dist/node.js";

const dir = process.argv[2] ?? "./wallet";
// To pin the wallet module, copy the host's manifest.json and the two files it names, and name that directory here.
const source = process.env.WALLET_MODULE_DIR;

const { wallet, mnemonic } = await ShieldedWallet.initialize({ options: { dir, source } });
if (mnemonic) {
  // The backup words go to a file beside the keyfile, never to the log.
  const file = path.join(dir, "backup-words.txt");
  fs.writeFileSync(file, `${mnemonic}\n`, { mode: 0o600 });
  console.log(`New wallet. Copy its backup words from ${file} to a safe place, then delete that file.`);
}
console.log(`Balance: ${(await wallet.getBalance()).balance} sats`);

const { invoice } = await wallet.createInvoice({ amountSats: 5, memo: "Order 17" });
console.log(`Pay 5 sats: ${wallet.getPayLink(invoice.encodedInvoice)}`);
const paid = await wallet.waitForInvoice(invoice.encodedInvoice);
console.log(`Order 17 is paid (${paid.receivedSats} sats). Balance: ${(await wallet.getBalance()).balance} sats`);

// To pay out: await wallet.transfer({ receiverAddress, amountSats: 5, intent: "payout-17" });
await wallet.cleanup();
