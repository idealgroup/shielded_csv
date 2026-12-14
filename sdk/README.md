# Shielded CSV wallet SDK

A small typed JavaScript API for a Shielded CSV wallet, in the browser or on a
server. One class, `ShieldedWallet`, shaped like Spark's `SparkWallet`. The
wallet itself is a WebAssembly module served by the network's wallet host;
this package loads it and wraps it.

> [!WARNING]
> Experimental and unaudited. The protocol's proof system is still stubbed and
> `mint` issues unbacked demo coins, so use it for test funds only.

It is not on npm. [Build it](#build) and copy the `dist/` folder into your
project (it has no dependencies), or install this directory
(`npm install <path to this repository>/sdk`). The doc comments of
[`src/index.ts`](src/index.ts), and of [`src/engine.ts`](src/engine.ts) for
the groups, are the reference; the build writes them to `dist/*.d.ts`.

## Quick start

```js
import { ShieldedWallet, ShieldedWalletEvent } from "./dist/index.js";

// Opens the wallet kept in this browser, or makes a new one.
const { wallet, mnemonic } = await ShieldedWallet.initialize();
if (mnemonic) showOnce(mnemonic); // a new wallet's 12 backup words

// Or bring a wallet back from its words:
// const { wallet } = await ShieldedWallet.initialize({ mnemonicOrSeed: "twelve words ..." });

const { balance } = await wallet.getBalance(); // bigint, in sats

wallet.on(ShieldedWalletEvent.TransferClaimed, (transferId, newBalance) => {
  console.log(`received ${transferId}, balance ${newBalance}`);
});

// Get paid: an invoice on a fresh address.
const { invoice } = await wallet.createInvoice({ amountSats: 1000, memo: "coffee" });
show(invoice.encodedInvoice);
await wallet.waitForInvoice(invoice.encodedInvoice); // paid and confirmed

// Pay. The intent is your own id for this payment: a retry with it never pays twice.
const transfer = await wallet.transfer({ receiverAddress: theirInvoiceOrAddress, amountSats: 1000, intent: "order-17" });

const { transfers } = await wallet.getTransfers(20, 0);
await wallet.cleanup();
```

[`examples/wallet.html`](examples/wallet.html) is a complete minimal wallet,
[`examples/accept.html`](examples/accept.html) a page that takes payments and
pays out.

## On a server

```js
import { ShieldedWallet } from "shielded-csv-wallet-sdk/node";

const moduleHash = "326f4412b0d5fd91…"; // the build you run: see Pinning the module
const { wallet, mnemonic } = await ShieldedWallet.initialize({ options: { dir: "./wallet", moduleHash } });
const { invoice } = await wallet.createInvoice({ amountSats: 5, memo: "Order 17" });
sendToCustomer(wallet.getPayLink(invoice.encodedInvoice));
await wallet.waitForInvoice(invoice.encodedInvoice);
```

The same class, with the wallet kept in a directory.
[`examples/server.mjs`](examples/server.mjs) runs with a pin
(`WALLET_MODULE_HASH=<hash> node examples/server.mjs ./wallet`) or with a
local copy of the module (`WALLET_MODULE_DIR=<directory>`). Needs Node.js 22
or newer.

- **The directory is the wallet.** `dir` holds the keyfile, seed included,
  of every wallet kept in it (see Several wallets), in
  `storage.<generation>.json` files readable by their owner only: the
  highest is the wallets as they are, and older ones are kept for a while.
  It must belong to the server's user and be writable by no one else, or
  it is refused. Keep it private, and back up the highest
  `storage.<generation>.json`; `claim.<generation>`, `lock` (with any
  `lock.takeover.<hash>`) and `module/` beside it are not part of the wallet. A directory of an earlier version
  of this SDK, with a `storage.json`, is refused.
- **One process at a time.** While a wallet of the directory is open, no
  other process, nor another worker thread of this one, may use it: a
  second is refused with `WalletInUseError`, and gets in once the first has
  called `cleanup()` on all its wallets. Threads check the open file
  descriptor against the lock file, so clock changes cannot displace the
  owner. With Node's default worker file tracking, the same process can
  reopen the directory after a worker is terminated. A restarted process
  can reclaim a dead process's lock even if it has the same PID. The lock
  records when its holder started, as the system gives it (on Linux from
  `/proc`, with the boot's id; on macOS and other Unix from `ps`), so a
  lock whose PID now belongs to an unrelated process, as after a container
  restart, is reclaimed too. So is the lock of a holder that has exited
  but that its parent has not yet reaped (a zombie, which keeps its PID and
  start), once the system confirms it: from the state in `/proc` on Linux,
  from `ps` elsewhere. Where the start cannot be read (Windows, no `/proc`
  and no `ps`, or a lock of an earlier version), any live process with the
  PID that is not confirmed a zombie counts as the holder, and its lock is
  kept; a state that cannot be read never counts as a zombie. Such a
  lock is replaced by one rename, never removed first, and by one taker at
  a time, which holds `lock.takeover.<hash>` while it looks again that the
  holder is gone. The guard's name hashes the target filename and the
  observed lock record, so it stays the same length after repeated
  crashes during takeover. The guard can itself be taken over if its
  owner dies, and is removed once the takeover is over.
  A save writes the whole state to a new file, claims the generation it
  read and commits the next one, with hard links that never replace a
  file: only one save can claim a generation, so one that got in anyway
  (another container on the same volume), or that read the state before
  another process saved, however long it was paused, is refused its saves
  instead of saving over the other. A save commits whole, or fails having
  committed nothing, but for one that committed and then could not sync
  the directory: it throws, as not known to be durable, and the wallet
  goes on from what it committed. A save that died between its claim and
  its commit is committed for it, as the state it claimed, once five
  seconds old (a wallet opened before then saves on from that copy); the
  copy keeps its file name for good, but once older than the generations
  kept it holds a tombstone instead of the keyfiles. A recovery creates a
  temporary file named for its target generation and checks that the
  generation is still needed before writing any keyfiles. Pruning removes
  these temporary links before freeing the generation's name. A paused
  recovery therefore cannot put back a pruned keyfile, even if it crashes
  on its next operation.
- **It runs the module with your server's rights.** A `source` on another
  machine, the default included, therefore needs `moduleHash` (see Pinning
  the module), and plain `http:` is refused except to this machine
  (`localhost`, `127.0.0.0/8`, `[::1]`). A local directory, or a URL on this
  machine, needs no pin and runs what it holds at each start; given
  `moduleHash`, it is checked the same way. A local directory has the
  layout of the host's `/sdk/`: `manifest.json`, and the build's two files
  in the directory its hash names (see Hosting).
  Everything is read from under the source: a manifest naming a file
  anywhere else (another host, or above the source's directory) is
  refused, and so is a redirect.
- **It needs a module with the storage option.** A wallet module without
  `GlassWallet.use_storage` is refused.
- **One directory per process,** loaded from one `source` for one network: a
  call that names another directory, source or network is refused. Its
  wallets are told apart by `name`. `options.storage` and `options.module`
  are refused: `dir` takes their place.
- **`getPayLink` needs to know the wallet app.** By default it links to the
  site the `source` belongs to; with a local directory as `source`, pass
  `options.walletUrl`, or the link goes to the default host.

## Several wallets

`options.name` picks one of the wallets a storage keeps: a page's
`localStorage`, your `options.storage`, or `dir` in Node. Each name is a
wallet of its own, with its own 12 words and its own backup, and any number
of them can be open at once in one page or process.

```js
const options = { dir: "./wallets" };
const { wallet: house } = await ShieldedWallet.initialize({ options: { ...options, name: "house" } });
const { wallet: prizes } = await ShieldedWallet.initialize({ options: { ...options, name: "prizes" } });
```

- A name is 1 to 64 of the characters `A-Z`, `a-z`, `0-9`, `_` and `-`.
  Without one the wallet is the storage's unnamed wallet, which is another
  wallet again. A wallet module from before named wallets keeps the
  unnamed one only: a call with a name is refused with it.
- `exists`, `remove` and `importKeyfile` take the same `name`.
- **A wallet opened by name should have to exist.** Names are compared as
  written (`User_42` is not `user_42`), and `initialize` makes a wallet when
  none is stored: pass `create: false` wherever the wallet was made before,
  and a mistyped name is a `WalletNotFoundError` instead of a new, empty
  wallet.
- **A storage keeps a wallet once.** Restoring a wallet from its words, or
  importing its keyfile, under a second name is refused while the first is
  there: two copies of one wallet, both in use, would sign from the same
  state. To rename one, export its keyfile, `remove` it and import it under
  the new name. The check holds across tabs: every call that stores, opens
  or removes a wallet (`initialize`, `importKeyfile`, `remove`) takes one
  more Web Lock, `shielded-csv-wallet-sdk:storage!`, over the whole storage
  for as long as it runs, whatever name it gives, so two tabs importing one
  wallet under two names take turns and the second is refused; in Node
  without Web Locks, the calls of the process take turns. `initialize` looks
  at what is stored and opens, makes or restores the wallet under that one
  hold, so a wallet another tab put in place meanwhile is never opened as
  the one asked for. A restore waits for its backup under it, so other
  changes wait meanwhile. An open wallet holds only its own name's lock.
- Each wallet makes one transaction per block and syncs by itself; more
  wallets do not make one of them faster.
- In Node all of a directory's wallets are in one file, written whole at
  every save: meant for a handful of wallets, not for thousands.

## Coming from Spark

| Spark | Here | |
| --- | --- | --- |
| `SparkWallet.initialize({ mnemonicOrSeed, options })` | `ShieldedWallet.initialize({ mnemonicOrSeed, options })` | Returns `{ wallet, mnemonic }`; see the first difference below. |
| `getBalance()` | `getBalance()` | `{ balance: bigint }`. |
| `getSparkAddress()` | `getAddress()` | The same address every time, for any amount; its text differs from call to call. |
| `createLightningInvoice({ amountSats, memo })` | `createInvoice({ amountSats, memo })` | `invoice.encodedInvoice`; a Shielded CSV invoice, not a Lightning one. |
| `transfer({ receiverSparkAddress, amountSats })` | `transfer({ receiverAddress, amountSats })` | An address or an invoice; optional `intent`. |
| `getTransfers(limit, offset)` | `getTransfers(limit, offset)` | `{ transfers, offset }`; `totalValue`, `createdTime`. |
| `on(SparkWalletEvent.TransferClaimed, (id, balance) => …)` | `on(ShieldedWalletEvent.TransferClaimed, (id, balance) => …)` | |
| `cleanup()` | `cleanup()` | |
| `payLightningInvoice`, `withdraw`, deposits, tokens | not in this API | Lightning payouts and on-chain withdrawals exist in the wallet module; deposits, Lightning receive and tokens do not exist in the protocol. |

What is different, and stays different:

- **The wallet is kept on the device.** Its coins live in the wallet's own
  keyfile (`localStorage`, `options.storage`, or `dir` in Node), not with an
  operator. So a storage holds its wallets, one per `name`; and the 12 words
  alone do not rebuild a wallet: `initialize({ mnemonicOrSeed })` restores from the encrypted
  backup the wallet keeps at the network's courier, and fails if there is
  none. Whatever is already stored is replaced only with `replace: true`.
- **A transfer settles with the next block.** `transfer` resolves once the
  transfer is published, with `status: "PUBLISHED"`. It is settled when its
  block lands, a few seconds later: `transfer:confirmed` fires and `status`
  reads `CONFIRMED`. `delivery` is a second thing, how far the transfer got
  toward the receiver (`NONE`, `ANNOUNCED`, `DELIVERED`, `FAILED`): the
  receiver's courier usually hears of it before the block, so
  `transfer:delivered` can come first and says nothing of settlement. The
  account makes one transaction per block, so transfers and gifts take
  turns, and `batchTransfer` puts several in one. The background sync that
  confirms, delivers and receives runs by itself while the wallet is open.
- **Retries are safe with an `intent`.** As in Spark, a `transfer` repeated
  blindly pays twice. Pass `intent` (your own id, at most 128 bytes) and a
  second transfer with it is refused. A failed transfer throws with
  `paymentOutcome`:
  - `not-made`: nothing was made, and the call may be made again;
  - `paid-before`: nothing was made now because its intent was paid earlier
    (`paidIntents`, by the transfers `paymentIdsPaid`): that payment stands,
    so take it as done and do not retry;
  - `made`: the transfers `paymentIds` are in the wallet and the sync
    finishes them: never pay it again;
  - `unknown`: look at the history before paying again.

  `paymentInterrupted` says an earlier payment was cut short after it was
  signed and still stands (`interruptedIds`); this call made nothing.
- **Know a payment by its invoice.** A transfer does not say who sent it.
  Make one invoice per payment you expect: `getInvoiceStatus(invoice)` and
  `waitForInvoice(invoice)` go by it, and an incoming transfer's `address`
  equals `invoice.address` of the invoice it settled. `getAddress()` is for
  when you do not need to tell payments apart. What is known of an invoice
  is what its address received, so invoices on one address share their
  payments: do not bill on the wallet's own address
  (`couriers.withTerms(await getAddress(), { amount })`), since one payment
  there is every such bill's. `waitForInvoice` refuses such a bill without
  `minSats`, and `getInvoiceStatus` of it counts everything the address
  ever received.

## API

`ShieldedWallet.initialize({ mnemonicOrSeed?, create?, replace?, options? })`
returns `{ wallet, mnemonic }`. Also static: `exists(options?)`,
`remove(options?)`, `importKeyfile(bytes, options?, { replace? })`,
`getModuleHash({ source? })`. `remove` and `importKeyfile` need the wallet
closed. `importKeyfile`, like `initialize` with words, replaces whatever is
stored under the name, a wallet or a keyfile this version cannot read, only
with `replace`. Options: `network`, `source`, `moduleHash`, `storage`, `name`,
`walletUrl`, `sync`, `syncIntervalMs`; in Node, `dir`. A page names the same
`source`, `moduleHash` and `storage` in every call: another is refused, also
in a call made while the first is still loading the module.

| `wallet.` | |
| --- | --- |
| `getBalance()` | `{ balance }` in sats, a bigint. |
| `getAddress()` | The wallet's address as text for a payer. The address is the same every time; the text is signed anew and differs, so compare `parseInvoice(text).address`. |
| `createInvoice({ amountSats?, memo? })` | `{ invoice: { encodedInvoice, address, amountSats, memo } }`. |
| `getInvoiceStatus(invoice)`, `waitForInvoice(invoice, { timeoutMs?, minSats? })` | `{ status: "OPEN" \| "PARTLY_PAID" \| "PAID", receivedSats, pendingSats, transferIds }`, for this wallet's own invoices. The wait ends when the invoice is paid in full, at once if it is already. For an invoice without an amount, it ends at the next payment. With `minSats`, earlier payments count toward the total. `timeoutMs` accepts any finite, nonnegative number of milliseconds. The deadline runs from the initial status check and applies even if a payment event runs before a delayed timer. Omit `timeoutMs` to wait indefinitely. |
| `parseInvoice(text)`, `getPayLink(invoice)` | Read an address or invoice, or the one a pay link carries (throws for anything else); a link that opens the wallet app to pay it (the text is not checked). |
| `transfer({ receiverAddress, amountSats?, intent? })`, `batchTransfer([...])` | Returns the `WalletTransfer`(s): `id`, `transferDirection`, `totalValue`, `status`, `delivery`, `address`, `coin`, `createdTime`. `receiverAddress` is an address, an invoice or a pay link. A batch is made whole or not at all. |
| `getTransfers(limit?, offset?)`, `getTransfer(id)`, `getPendingTransfers()` | History, newest first (a page is empty past the end); one transfer; incoming transfers seen whose block has not landed, as `{ coin, address, totalValue, createdTime }`. Ids are decimal strings that count from 0 in each wallet; `coin` is what is unique across wallets. |
| `on(event, listener)`, `off(event, listener)` | `ShieldedWalletEvent`: `TransferClaimed` (received and in the balance), `TransferIncoming` (seen, its block not landed; not every transfer is seen that early), `TransferConfirmed` (an outgoing one is settled), `TransferDelivered` (handed to the receiver's courier, usually before it is settled), `BalanceUpdated`, `MailArrived` (contacts and requests, not payments), `SyncError`. |
| `getTransferProof(id)`, `claimProof(proof)` | Hand a confirmed transfer over by hand, for an address that names no courier; taking the proof records it as handed over. The claim returns `{ claimed, rejected, deferred }`. |
| `getMnemonic()`, `exportKeyfile()`, `getIdentity()` | Backups (secret) and the wallet's identity. |
| `mint(amountSats)` | Unbacked demo coins, in the balance and spendable at once. Returns `{ balance }`. |
| `sync()`, `getPublisherStatus()`, `getExplorerUrl(id)` | One sync round now; lookups. |
| `cleanup()` | Stop the sync and close the wallet, once the calls already made have finished; calls made after it are refused. |
| `contacts`, `couriers`, `gifts`, `steps` | The groups below. |

### `wallet.contacts`

Two wallets become contacts like this: A hands out `publicCard()`; B calls
`add(name, card)` and may `request(id, ...)` a payment, which reaches A as an
introduction; A calls `acceptIntroduction(mailbox, name)`. Everything between
contacts travels through the courier, sealed to the recipient, and arrives
with the background sync; `mail:arrived` says when a list changed.

| | |
| --- | --- |
| `publicCard()`, `rotatePublicCard()` | The card others introduce themselves to. |
| `list()`, `add(name, card)`, `rename(id, name)`, `remove(id)`, `newCard(id)` | The contacts. |
| `introductions()`, `acceptIntroduction(mailbox, name)`, `dismissIntroduction(mailbox, hashes)`, `dismissSettledIntroduction(mailbox, hashes)` | People who introduced themselves. |
| `request(id, { amount?, memo? })`, `cancelRequest(id, hash)`, `sentRequests()` | Ask a contact to pay. |
| `incomingRequests()`, `receivedRequests()`, `dismissRequest(hash)` | What contacts asked of you. |
| `payee(invoice)`, `attribution(invoice)`, `canAttachCard(invoice)` | Whom a transfer goes to, and what it may disclose. |
| `shareCard()`, `setShareCard(on)` | Send your card with transfers to non-contacts. |

A transfer discloses nothing unless asked: `transfer({ ..., tell })` tells the
contact `attribution(receiverAddress)` names who paid, and `attachCard` sends
your card so the receiver can add you (`payerCard` on their transfer).
`requireUnpaid` and `listed` refuse an invoice that was settled meanwhile.

The memo of a request is the only free text; there are no other messages.

### `wallet.couriers`

| | |
| --- | --- |
| `set(courier \| null)` | The courier new invoices name and mail is pulled from. |
| `collectFrom(couriers)` | Also pull mail at these couriers. The network's own is always pulled. |
| `forContacts()`, `setForContacts(courier \| null, { contact? })` | The courier your cards for contacts name. |
| `withCourier(invoice, courier \| null)`, `withTerms(invoice, { amount?, memo? })` | Re-sign one of your invoices with another courier or other terms; a term left out stays, `null` removes it. |

### `wallet.gifts`

A gift is coins paid to a throwaway account named by a secret; whoever holds
the secret can sweep them, so send it like cash.

```js
const secret = wallet.gifts.newSecret();
save(secret);                                  // before paying: only the secret reaches the coins
await wallet.gifts.give(secret, 5);
// ...the recipient, in their wallet:
const claim = await wallet.gifts.claim(secret); // { status: "received", coin } | "landing" | "already_claimed" | "empty"
```

`claim` is safe to repeat until it says `received`, and two calls for one
gift at the same time are one claim. Two wallets claiming the same gift,
in one page or process or in two tabs, take turns: one receives it, and the
other is told `landing` until the first has it, then `already_claimed`. The
giver takes an unclaimed gift back the same way. `getStatus(secret)` says
where a gift stands.

- **A secret is for one gift.** Once a gift is claimed its account cannot
  be swept again, so `give` refuses a claimed secret: coins given to it
  would be lost.
- **`give` has no intent.** It takes its turn with transfers, and a
  failure carries `paymentOutcome` as a transfer's does, but a second
  `give` under one secret is a second payment into the gift. After an
  `unknown` outcome, look at `getStatus(secret)` and at the history before
  giving again.
- A claim under way is finished before `cleanup()` returns, which can take
  as long as the claim waits for its block.
- `received` means the coin is in the balance. The gift's own keyfile,
  kept in the storage until then, is removed after it; a storage that
  refuses that does not fail the claim but fires `sync:error` with the
  step `gift_cleanup`, and claiming the gift again answers `received` and
  removes it.

### `wallet.steps`

The payment flow one step at a time, for a wallet initialized with
`sync: false`: `createCoin` (any number) → `publish` → `ratchet` until it
lands → `deliver` each transfer. Also `ratchetPending`, `holdsReceipt`,
`pendingNullifier`, `deliverPending`, `refreshPublications`,
`updateLedgerState`, `backUp`.

The module refuses a step out of order, so a mistake stalls a transfer rather
than losing money: while a published transaction awaits its block no new coin
can be made, and nothing confirms or is delivered until you call `ratchet` and
`deliver`. `wallet.sync()` is these same steps in the right order.

## Rules that matter

- **Amounts are whole sats, and more than none.** A transfer, gift, invoice
  (`couriers.withTerms` included) or mint of 0 is refused, and so is a
  transfer without `amountSats` to an invoice that asks for 0, and a wait
  for 0 (`minSats`). An amount you pass (`amountSats`, `minSats`) is a
  number or a bigint; `minSats`, a total, may be past what a number holds
  exactly. What comes back is a bigint for a balance, as in Spark, and for
  an invoice's totals (`receivedSats`, `pendingSats`), which add up
  payments; a number everywhere else (`totalValue`), so convert before you
  subtract one from the other.
- **One tab at a time per wallet.** A second `initialize` of the same wallet
  (the same `name`) throws `WalletInUseError` while it is open, here or in
  another tab. That needs Web Locks and a secure context (https or
  localhost): `initialize` refuses a page without them. In Node another process is
  refused the whole directory while a wallet of it is open.
- **In a page, the wallet is in `localStorage`** unless you pass
  `options.storage`: an object with `getItem`, `setItem` and `removeItem`
  whose `setItem` has stored the value by the time it returns (anything
  else is refused; `null` is none). A page or process has one such storage.
- **Not the wallet app's wallet.** The unnamed wallet of a page's
  `localStorage` is kept under the key the network's wallet app keeps its
  own under, and the app keeps more of it than the SDK sees (a copy shared
  between its tabs that can be newer, a wallet made ahead that it may
  discard): it would put its own back over what the SDK saved. So the SDK
  refuses that wallet on the app's origin (the one `walletUrl` names) and
  on any origin where the app has kept a wallet; there, open a wallet by
  `name` or pass a storage of your own as `options.storage` (`localStorage`
  itself, or `null`, passed so, is the same store and refused the same). Elsewhere, while the SDK has it open it
  holds the app's lock (`glass-wallet`), and a gift claim holds the one the
  app's claim of that gift takes, so an app opened on the origin later
  waits for the SDK rather than save over it.
- **The 12 words and the keyfile are the money.** Never log or send them.
  `ShieldedWallet.remove()` without them loses the coins.
- **What is wrong with a call is said at once.** A transfer that names no
  receiver, an intent that is no text, a receiver that is no address or
  invoice of this network, one intent or one address named twice in a batch
  (whatever texts name it): refused as `not-made` before the call waits for
  its turn. `batchTransfer([])` does nothing.
- **`cleanup()` finishes what was asked.** A transfer, gift or other call
  already asked for is finished before the wallet closes, and a sync round
  under way stops at its next step, raising no `sync:error`. Every call on
  the wallet made once `cleanup()` is called, in the same tick too, is
  refused at once ("the wallet is closed"); a transfer, gift, mint or
  `claimProof` as `not-made`.
- **The sync runs every `syncIntervalMs`,** 4000 by default, at least
  250 and at most 2147483647 (about 24.8 days, the longest a timer holds). If the publisher refuses a transaction because it cannot store it,
  the sync raises `sync:error (publish)` and asks again once a minute;
  transfers wait behind it meanwhile, and one that waits two minutes is
  refused with that reason.
- **A listener's errors are its own.** One that throws, or an async one
  that rejects, is logged and does not stop the wallet.

## Hosting

`initialize` reads `manifest.json` at its `source`, by default
`https://wallet.shieldedcsv.com/sdk/`, and loads what it names:

```json
{ "glue": "326f4412b0d5fd91/glass_wallet.js",
  "wasm": "326f4412b0d5fd91/glass_wallet_bg.wasm",
  "network": { "publisher": "...", "chain": "test" } }
```

- `glue` and `wasm` are the wasm-bindgen output of the wallet (`--target
  web`), so they never change under their names and are cached for good.
  The directory's name is fixed, since a pinned app goes to it without the
  manifest: the first 16 hex digits of the build's hash (see Pinning the
  module), with the files called `glass_wallet.js` and
  `glass_wallet_bg.wasm`. A host that names them otherwise serves unpinned
  apps and no pinned one;
- `network` is the network description the wallet app itself uses.

One reading of the manifest names both files, so the glue and the wasm are
always of one build. If a named file is gone (the host deployed a new build
since), `initialize` reads the manifest again and loads what it names now.

The host serves all of it with `Access-Control-Allow-Origin: *`, the wasm as
`application/wasm`, and the manifest without long-lived caching, so that every
site picks up a new wallet build when the network upgrades. A redirect on the
way needs the same header. A page with a Content Security Policy must allow
the source in `script-src` with `'wasm-unsafe-eval'`, and the source and the
network's services in `connect-src`.

The module runs with the wallet's keys, so `source` is a constant of your
page: never take it from the URL or from user input. `options.network` uses
another network description, and `options.walletUrl` points `getPayLink` at
another wallet app (by default the site `source` belongs to).

`initialize` checks that the module has every call this SDK makes and fails
with "this SDK is out of date" if the hosted module has moved on.

### Pinning the module

The module holds the wallet's keys, and without a pin your users run
whatever build the source serves at that moment: whoever controls the source
controls their coins. `options.moduleHash` names the one build to run:

```js
const moduleHash = "326f4412b0d5fd91…"; // 64 lowercase hex digits, a constant of your app
const { wallet } = await ShieldedWallet.initialize({ options: { moduleHash } });
```

- The hash is the SHA-256 of the two files' own SHA-256s, in lowercase
  hex, the glue's then the wasm's, each followed by a newline: in a shell,
  `{ sha256sum <glass_wallet.js | cut -c1-64; sha256sum <glass_wallet_bg.wasm | cut -c1-64; } | sha256sum`.
  `await ShieldedWallet.getModuleHash()` gives it for the build the source
  serves now. That says what is served, not that it is good: take the hash
  of a build you have reason to trust.
- The build is fetched from its own directory under the source (the first
  16 digits of the hash, the name the host gives it) and checked before any
  of it runs. Other bytes are refused and nothing is run or stored.
- A pinned app keeps running its build after the host moves to a new one,
  for as long as the source still has that build's directory. The host
  keeps a few earlier builds; to depend on none of that, serve a copy of
  the directory yourself and name it as `source`. In Node the checked
  build is also kept in `dir` (`module/<hash>.js` and `.wasm`), and a
  restart runs it from there, checked again, while the host is down or
  after it dropped the build.
- When the network changes its rules, an older build can no longer talk to
  it: a pinned app then needs the new build's hash. That is the price of the
  pin, and why it is not required.
- The network description (which services to talk to, and the keys the
  wallet checks them against) still comes from the source's manifest. Pass
  `options.network` to fix that as well; in Node a pinned start with it
  reads nothing from the source once the build is kept.
- In a page the pinned module is imported from a `blob:` URL: a Content
  Security Policy must allow `blob:` in `script-src`.
- A page is pinned in every call or in none. `exists`, `remove` and
  `importKeyfile` load the module too, so they take the same `source` and
  `moduleHash` as `initialize`; a call that names another is refused, since
  it would run the source's current build beside the wallet's keys.

## Not covered

Withdrawals to Bitcoin and Lightning, tips and faucet claims are in the wallet
module but not in this API. Attaching app data to a payment (a note) is not
in the module yet.

## Build

From this directory, in the repository's `nix develop` shell, which has
`tsc`:

```sh
npm run build   # src/ -> dist/
```

Outside it, `npm ci` first installs the TypeScript the lock file pins.
`dist/` is not committed. The tests run the built package in Node.js against
the wallet module built from this checkout
(`scripts/build-wasm.sh web/client/pkg` from the repository root), with no
network:

```sh
npm test
```
