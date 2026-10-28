# Glass Coins web app

Browser wallet over `crates/wallet-wasm`, and a block explorer, served by a small Node.js static file server (`server.js`; any server that serves `dist/` the same way would do). Coin proofs, invites and payment links travel through the node's courier; nothing in the app keeps state on a server of its own.

The UI is React with [interior.dev](https://www.interior.dev/) components, copied as source into `client/src/components/interior` (MIT, see the `LICENSE` there), styled with Tailwind in black and white only: white on black in dark mode, black on white in light mode, no greys or accent colour (errors stay red). Every button is a PressDepth, copying included. `client/src/main.jsx` is the app; `client/src/client-wallet.js` drives the wasm wallet. It is one screen with no overlays, sized for the visible area of a small phone (an iPhone mini or SE with the browser's bars): the page itself never scrolls, and a long history scrolls in its own area. A segmented control at the bottom, where the thumb is and with nothing under it, switches between Activity (balance and history, with Hold for backup and Explorer just above the bar), Request (the amount asked and the QR, with Import and History just above the bar; under it one line of what the request asks, each part its own popup (the amount, the message, the courier), and Share on a phone or tablet (Copy on a desktop) as text; a swipe, the chevron at the right edge, or History turns to the requests asked and back, and History gives way while the number pad is open; tapping the QR copies, and the link says so) and Send (the payment request field, with a Paste button inside it while empty and scan and invite beside it, above the bar; the number pad and slide to send below it; scanning and inviting show numbered steps above the bar and Back below). Each sent transfer's history row has a small share button for its coin proof: it opens the system share sheet with the proof file, or saves the file where files cannot be shared. Until the transfer's sigil is on-chain there is no proof, so the button is greyed and a tap or hover opens a popover saying so. While a sent payment's sigil is not on-chain the wallet cannot sign another; a send then offers Queue, which keeps the payment in this browser (`glass_queued` in `localStorage`, not in the keyfile) as a Queued row in Activity. Its button opens a menu: Send opens Send with the request and amount filled in, to confirm with the slide again (a successful send removes the row), and Remove drops it. While a sent payment is still pending, Send is greyed with a line saying to send once the last payment is on-chain. A payment to this wallet shows in Activity as Incoming as soon as the payer's publisher has accepted it (the payer's announcement in the courier with the publisher's receipt, `incoming()`; the payer's wallet posts it once the sent payment shows as Pending, and again from the background cycle if that failed, so it never holds up the send), not in the balance until its proof arrives and it becomes Received. A payment request is read with the static `GlassWallet.parse_request(network, request)`, outside the wallet queue, so a pasted request is ready at once even while the background cycle waits on the network. Import on Request credits the coin a payer's proof file carries. Recursive proofs are stubs, so where the payee's courier has the proof the shared file is a 200 KB placeholder saying so; importing it changes nothing, as that coin arrives through the courier. A payment to a bare address has no courier: its row says to share the proof with the payee, the button shares the real proof (fetched ahead, since sharing must start within the tap), and the payment counts as delivered once it is shared or saved. The background cycle never downloads a proof by itself. Every tab's top section has the same height, so the bar never moves, and the whole wallet is a fixed-height block centred on taller screens. The 12 backup words are entered and shown in a numbered grid in a modal (`client/src/mnemonic-input.jsx`): paste fills it, words complete from the BIP39 list (`client/src/bip39-english.js`, taken from the `bip39` crate), and unknown words are marked. Restoring from the words alone is not supported yet (`initialize` in `client-wallet.js` opens only the stored wallet): the balance lives in the keyfile.

## Motion

Everything that changes on screen animates, with [Motion](https://motion.dev) as the interior components do, and only through opacity and transforms (a banner's height as it opens and closes is the one exception). `client/src/motion.jsx` holds the shared timing: the interior components' spring for things that move, and short fades (180 ms in, 120 ms out) for things that change in place. A pane slides in from its tab's side while the one it replaces fades out toward the other and takes no taps. The login and the wallet cross-fade, as do the top sections above the tab bar, Send's pad, scanner and invite, the empty Activity and its history, and labels that change in place (Copy, Share, Import, Slide to send, a history row's status). History rows fade in and out while the rest glide into place, banners open and close, and the typed amount pops each digit in. Reduced motion (`MotionConfig reducedMotion="user"`) keeps the fades and drops the movement.

## Requests, several payees, backup

**Requests with an amount.** Request shows a request for any amount by default. Request's top section shows the amount the request asks, where the balance is on Activity (₿ 0, any amount, by default); tapping it swaps the QR for Send's number pad, starting from 0, and tapping it again, or the check key beside 0, takes the amount typed (0 asks any amount) and shows the QR of the request for it. Under the QR, the message opens a field for the note the payer sees, in a popover like the courier dropdown. Neither has buttons: a tap beside it (or Escape, or Enter in the message) closes it and takes the change; either asks a new request with the other kept and shows its QR, which replaces the one on show in Requests unless that one was paid. With neither, the any-amount request shows again. Each such request is on an address of its own, so the payments received on that address answer it: Requests lists them, newest first, Open, partly paid, or Paid, and tapping one shows its QR again. They are kept in this browser (`glass_requests`), with what each has received, since the wallet's history the app reads is its latest twenty transfers.

**Courier.** The line under the QR names the courier the requests name (via its host, or "no courier"); its dropdown chooses this network's courier, any courier added in this browser, or none, and Add a courier takes a new one once it answers. Changing it rewrites the request on show to name the new courier on the same address (`GlassWallet.with_courier`, static), so the QR changes at once. The choice is remembered in this browser (`glass_courier`), and every courier chosen is pulled from (`glass_couriers`), since a payment to a request issued earlier goes to the courier that request named. With no courier, a request names none: its payer shares the proof as a file (the row's share button), and the payee imports it with Import under Requests. Invites and payment links keep meeting through this network's courier.

**Several payees on one sigil.** In Send, once the pad has a request and an amount, a + beside the amount keeps that payment and puts a new one on the pad. The line under the amount then reads "2 of 3" with ‹ › to step between the payments, each brought back onto the pad to check or change, the total of all of them, and × to drop the one on show. The slide pays them all in one `pay` call: one sigil, one finalisation; an empty payment is left out, and a half-filled one is shown to finish first. A payment link is paid on its own. If the last payment is still landing, Queue keeps each payee as a queued row.

**Backup.** Hold for backup shows the 12 words and offers Save wallet file: the keyfile, through the share sheet where the device has one, else as a download. The words restore the keys but not yet a balance, which lives in the keyfile, and this browser's storage can be cleared, so the file is the backup that counts. On the login screen, I already have a wallet takes the words or, with From file, a saved wallet file, which replaces the unused wallet made in the background. Anyone with the file can spend the wallet.

## Invites and payment links

Both meet through the node's courier (`client/src/rendezvous.js`), so the app needs no server of its own for them. A link carries a random secret after the `#`, which never reaches a server: SHA-256 over a tag and the secret names one courier mailbox per direction, and the messages are sealed with AES-GCM under another hash of it, so the courier holds only opaque bytes and only whoever has the link can read or write them. Each side polls its mailbox every 1.5 s; messages wait for the courier's proof lifetime, so neither side has to be online when the other writes.

- **Invite** (`?invite#…`, Send's invite button): the invitee's wallet posts its request for the payer, whose Send fills it in; once paid, the payer posts that it paid, and the invitee's banner says so. A browser that already has a wallet pays into it.
- **Payment link** (`?pay-link#…`): see above.

## Explorer

`/explorer` (`client/explorer.html`, `client/src/explorer.jsx`, linked from Activity and from a sent payment's row) shows what the node's [explorer service](../API.md#explorer) serves, in the wallet's style: Landed, every Mutinynet block from the last one scanned down, newest first, a Shielded CSV block (one whose transactions carried sigils) in full and each run of blocks without sigils as one quiet row that opens to list them. A transaction shows its whole id, linking to the DA chain's explorer, and Show annex lays its Taproot annex out as tappable parts: the annex prefix and data tag, the publisher key and its bundle signature, then per anchor group the anchor and its one-byte count, each run of other accounts' sigils folded into "…", and this browser's own sigil highlighted field by field (nullifier, state commitment, signature); tapping a part shows its bytes and what it means; Pending, the bundle in the mempool and the sigils the publisher accepted, each with a receipt, that no bundle holds yet (preconfirmed); and Yours, where each sigil this browser's wallet signed stands. Only public data is shown: a sigil is a nullifier, a hiding commitment, an anchor and a signature, with no amount, address, payer or payee. Yours comes from this browser alone: the wallet keeps its sent payments' nullifiers with its cached history (`glass_app_cache`), and the explorer page reads them there.

## Contacts

Counterparties keep sharing one long-lived address, so the app lets you name it: tapping a history row's label names its payee, or, for a payment received, whoever this wallet's address was given to, and the rows then read "Paid Bob" or "Received from Alice". When a payment goes out, the request it paid is remembered with the payee's address, so a named payee can be paid again from its row (Pay again) or from the Contacts button that Send shows beside scan and invite once there is one; Send then says who it is paying. Names and requests stay in this browser (`glass_contacts` in `localStorage`), never in the keyfile.

## Storage

The keyfile is the whole wallet, kept unencrypted in `localStorage` by the wasm wallet (see [the wallet lifecycle](../docs/wallet.md)). The page holds a Web Lock while it is open, so a second tab on the same browser refuses to open the wallet: two tabs on one keyfile could each sign a sigil with the same key.

## Loading without waiting

Nothing on screen waits for the wasm (about 320 KB compressed: `scripts/build-wasm.sh` builds it for size, with libsecp256k1's small tables and URL parsing for ASCII hostnames only), which loads underneath:

- a stored wallet renders at once with the balance, history and BTC price it last showed, kept in `localStorage` next to the keyfile;
- without a stored wallet, `index.html` carries the login screen and a new wallet's Activity prerendered (`client/src/login.jsx`, `client/src/shell.jsx`, rendered by `build.mjs`), so both show before any script runs: Create swaps in the wallet at once, and the app takes over from the last tap when its script arrives. A wallet is made in the background meanwhile. Until it can issue a request, the Request screen shows a payment link instead (`?pay-link#…`, see [Invites and payment links](#invites-and-payment-links)): whoever opens it goes straight to the amount, and the wallet posts its request through the courier as soon as it has one; a payment confirmed before then goes out when it arrives, and gives up after ten minutes without one. The link works only with this app on the same origin. A stored wallet or an invite hides the prerendered screens before the first paint;
- an invite link opens the wallet screen at once with a banner; the wallet is made behind it and its request goes back to the sender through the courier. A browser that already has a wallet keeps it, and the payment comes to that wallet;
- the wallet always keeps one payment request issued ahead (`glass_next_request`); its address is issued and saved in the keyfile like any other, so the Request screen shows its QR in the first frame and issues the next behind it;
- the sender's app makes the invite's secret, so the invite QR shows at once;
- a payment returns to Activity as the slide completes: its pending row appears there and the balance flashes; a failure shows as a banner there with a retry.

The build (`build.mjs`) names everything under `dist/assets/` by content hash and writes brotli and gzip copies; `server.js` serves those with a one-year immutable cache and revalidates `index.html`, which preloads the bundle and the wasm and carries the stylesheet and `client/network.json` inline.

## Build

From the repository root ([toolchain](../CONTRIBUTING.md#browser-target)):

```sh
scripts/build-wasm.sh web/client/pkg
cd web
npm ci
npm run build
```

Rebuild after changing the wallet crates, `client/` or `client/network.json`; the output (`dist/`) is not committed.

## Run

From the repository root, start a node, then the server in a second terminal:

```sh
cargo run -p glass-cli --bin glass -- node --config config/glass_coins.example.toml
cd web && npm start
```

Open http://localhost:3000. `client/network.json` points the wallet at that node and its courier; it is built into `dist/index.html`, so rebuild after editing it.

The wallet keeps its keyfile, seed included, as hex in the page's `localStorage`, unencrypted. Any script that runs on the origin can read it, and clearing site data deletes the account. See [the wallet docs](../docs/wallet.md) for what the keyfile holds and why a mnemonic alone does not restore it.

## Deploy

[The deploy workflow](../.github/workflows/deploy.yml) builds the app with the node and rolls both out to the demo host; units and Caddyfile are in [`deploy/`](../deploy).

Upgrade the publisher before the wallets. A publisher without receipts answers `200 accepted`, which a receipt-aware wallet rejects as malformed after the publisher has queued the sigil. Nothing is lost: the wallet keeps the sigil pending and resends it on every `publish`. But every retry fails the same way until the publisher is upgraded (then it answers with a receipt) or the sigil lands (then it answers `409 in-ledger`), and until then the payments show as pending.
