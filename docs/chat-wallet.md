# Chat wallet: a Delta Chat bot frontend

A wallet that lives in a Delta Chat bot on the owner's own device. The owner
drives it from a wallet mini-app inside the chat; bots hand each other payment
requests and coin proofs as chat messages. Read before changing
`crates/chat-bot`, the mini-app build under `web/xdc`, or how requests and
proofs travel between people. The wallet flows it drives are in
[Wallet lifecycle](wallet.md); the objects it carries are in
[Protocol formats](protocol.md).

The same caveats as the rest of this repository apply: the proof system is
stubbed and there is no bridge ([status](status.md)), so this is a demo of the
transport and the user experience, not a wallet for real value.

## Why a chat bot

Every Glass Coins payment has two halves. One sigil goes to the ledger through
a publisher; the coin proof goes to the payee by any channel the two parties
share. The SDK treats that channel as pluggable: `Destination::Courier` posts
to the node's HTTP mailbox, `Destination::FileDownload` hands the proof back
to the platform, and `Origin::Handoff` credits whatever the platform was
given (`crates/wallet/src/service.rs`). The browser wallet uses the courier,
and meets other browsers through it for invites.

Delta Chat is a better channel than the courier: end-to-end encrypted,
store-and-forward while the payee is offline, addressed by contact rather than
by URL, and already installed on the payee's phone. A coin proof is at most
512 KiB (`MAX_PROOF_BYTES`, `crates/node/src/courier.rs`), well inside what
chatmail relays accept as an attachment. With the bot as the channel, no
courier needs to run.

## Scope

What exists (the desktop demo):

- One owner, one bot, one wallet keyfile. The bot is the library in
  `crates/chat-bot` (Rust, linking `glass-wallet` and the `deltachat` core
  crate), run either by the **Shielded Wallet** desktop app (`desktop/`, a
  menu bar item that starts at login) or by the `glass-bot` command for
  development.
- The owner's interface is the **wallet mini-app** ("Shielded Wallet"): the
  web wallet's UI, packaged as a webxdc app the bot sends into the owner's
  chat. No language model anywhere; every action is a tap the owner makes in
  the app, and the owner never copies anything between bots.
- Wallets that know each other (**contacts**) ask each other for payment
  directly; the asked owner gets a notification and a Pay button.
- Wallets meet through what their owners already do in Delta Chat: a request
  or a wallet card shared into a human chat and forwarded to one's own wallet.
- One-to-one chats only. The bot ignores groups.
- Counterparties who run the same bot, and counterparties who are a person
  paying by hand from the CLI or the web wallet.

Deferred: group chats (a bot in a room sees every message and a proof posted
there reaches every member), more than one device holding the wallet, a PIN
(Delta Chat Desktop has none; the slide-to-send is the authorization), and any
natural-language interface.

## Parties and components

```mermaid
flowchart LR
    subgraph OwnerApp[Owner's Delta Chat]
        MiniApp[Wallet mini-app: web UI, no wasm]
    end
    MiniApp <-- "webxdc status updates, 1:1 chat" --> Chat
    subgraph Device[Owner's device: glass-bot]
        Chat[chat side] <--> Wallet[wallet task: WalletService]
        Wallet --> Keyfile[(keyfile + lock)]
        Chat --> Store[(bot state)]
    end
    Wallet -- HTTP --> Node[publisher, vRPC, validator]
    Chat <-- "requests, proofs, receipts, 1:1" --> Peer[Another wallet's bot, or a person]
```

- **Owner.** A person with the Delta Chat app. They never hold the keyfile;
  the mini-app in their chat with the bot is the UI, and the same chat keeps
  the wallet's log as ordinary messages.
- **Mini-app.** The chat wallets' interface (`web/client/src/chat-main.jsx`) built
  as a webxdc container with the wasm wallet replaced by a thin client that
  forwards each call to the bot. See [The mini-app](#the-mini-app).
- **Bot.** One Delta Chat account of its own, on an always-on-enough device
  the owner controls. Two halves in one process (`crates/chat-bot/src`):
  the **wallet task** (`wallet.rs`) is the one owner of the `WalletService`
  and the keyfile, answers the app's calls and runs the background cycle;
  the **chat side** (`chat.rs`) owns the Delta Chat account, reads the app's
  updates, pairs with other wallets, carries requests and proofs, and writes
  the owner's log. They talk over channels; nothing else touches the wallet.
- **Keyfile.** The wallet, as `glass wallet` keeps it (`FileStorage`,
  `crates/wallet/src/storage.rs`): seed, state, pending sigil, history, with
  an exclusive `.lock`, so a second process cannot open it.
- **Bot state** (`<keyfile>.bot.json`, `state.rs`): the owner's contact and
  chat; the mini-app message the bot listens to and the last update serial
  handled; the bot's own invite link, fixed on first run; the requests issued
  ahead; each sent payment's `reply` link and whether its proof went out; the
  **peers** (other wallets, by address, with their name and 1:1 chat); and
  the **inbox** of requests waiting for the owner.
- **Counterparty.** Another wallet's bot, or a person who pays and receives
  by hand.

## The `reply` record: how a payer's bot finds the payee's

A payment request may carry an optional record, TLV type 9 `reply`
([protocol formats](protocol.md#payment-requests)): the payee bot's Delta
Chat **invite link** (`https://i.delta.chat/#…`). Every request the bot
issues carries its own link and names no courier. The link is fixed when the
bot first runs, so every request it ever issued points at the same code. The
record is odd-typed, so a wallet that does not know it skips it, and a request
so marked still pays like any other from the CLI or the web app.

That is how the proof finds its way without a courier: the payer's bot reads
the link and sends the proof to the payee's wallet if it is already a peer,
or joins the link now (SecureJoin, whose handshake chatmail relays admit) and
sends once the handshake is through. The payee chose where to be paid, so
following the link in the request is sound. The link is a stable pseudonym of
the bot, see [Privacy](#privacy).

A request without the record (a bare address, a CLI request without one) pays
normally, and the bot says on its console that the proof must be handed over
by hand; the app shows the payment completed, as the proof exists.

## Contacts: how two wallets meet

A wallet's contacts are its peers: other bots it has a 1:1 chat with. Once two
wallets are peers, either owner asks the other from the app (Request → Ask →
a name), and the proof of the payment goes back the same way. Wallets become
peers in any of these ways, all of them things a person can do in Delta Chat:

- **Through a request.** Bob shares a request from his app into his chat with
  Alice. Alice forwards that message to her wallet. Her bot reads the request,
  names the asker after the `reply` link (`n=` in the link: "Bob's wallet"),
  and puts it in her inbox. When she pays, her bot joins Bob's wallet through
  the link; Bob's bot records Alice's wallet as a peer when it arrives, and
  Alice's records Bob's when the handshake completes.
- **Through a wallet card.** Add contact, at the bottom of the Contacts
  menu (the person button at the wallet's top right corner, listing each
  contact with Pay and Ask), sends the
  wallet's own invite link into a chat the owner picks, with a line saying to
  forward it to one's wallet. The other owner forwards it; their bot joins the
  link, and both bots record each other. No payment is needed.
- **Directly.** Anyone who joins a bot's invite becomes a peer of that bot,
  and a request a bot receives from a wallet it does not know makes that
  wallet a peer too, so the answer can go back.
- **By configuration.** `glass-bot --peer Name=<invite link>` pairs at start,
  for setups where the links are known in advance. The name given is what the
  owner's app shows.

The forward is the one gesture a person makes: a webxdc app cannot read its
owner's other chats, so the owner hands a request or a card to their wallet
the same way they would hand it to a person.

## The mini-app

> **Desktop, icons and QR as solid squares.** Delta Chat Desktop 2.65
> (Electron 43, Chrome 150) on an Apple Silicon Mac paints every filled path
> in an app window as its bounding box: button icons become squares and the
> QR a purple square, while the main window is fine. It is Chromium's Skia
> Graphite rasterizer, not the app; `open -a DeltaChat --args
> --disable-features=SkiaGraphite` renders both correctly. Diagnosed from the
> QR canvas: its white margin read as the shield's purple over black.

A webxdc app is a zip of static files that a messenger runs in a sandbox
inside a chat. The sandbox has **no network access**, so a wasm wallet inside
it could neither publish a sigil nor fetch a proof. That decides where the
wallet lives: in the bot, with the app as a remote control. The app and the
bot talk through webxdc status updates (`webxdc.sendUpdate`,
`webxdc.setUpdateListener`), which the messenger delivers to both members of
the 1:1 chat the app was sent in; Delta Chat core gives the bot each one as
an event and lets it send its own.

The web app's UI speaks to the wallet through one module,
`web/client/src/client-wallet.js`, whose functions call into the wasm package.
The mini-app keeps the UI and swaps that module for `web/xdc/client-wallet-xdc.js`,
which sends every call as an update and resolves on the bot's reply. The
envelope, inside the update's `payload`:

| direction | payload | meaning |
| --- | --- | --- |
| app → bot | `{"req": id, "call": "<name>", "args": [...]}` | A `client-wallet.js` function, by name, with its arguments |
| bot → app | `{"res": id, "ok": value}` / `{"res": id, "err": "message"}` | Its result, or the wallet's error text |
| bot → app | `{"push": {...}}` | The whole snapshot the app renders from, after every change |
| bot → app | `{"event": {"type": ...}}` | A wallet event, for the app to refresh on |

The snapshot (`wallet.rs`, `snapshot`) holds `balance` (a number), `history`
(rows in the shape the UI already consumes, `view.rs`), `pool` (requests
issued ahead), `contacts` (`[{id, name}]`, the peers), `inbox`
(`[{id, from, amount, memo, request}]`) and `invite` (the bot's own link, for
Add contact). Status updates persist and replay when the app opens, so the
app ignores replies to calls it is not waiting on and takes the latest `push`
as its state.

The wallet task answers (`wallet.rs`, `dispatch`): `getBalance`, `getHistory`,
`transferCount`, `createRequest(amount, memo)`, `createLightningInvoice`,
`parseRequest`, `payLightningInvoice`, `payMany`, `coinProof`,
`receive`/`importProof` (the proof as text), `mint`, `address`, `topUp`,
`requestFrom(contact, amount, memo)` and `declineRequest(id)`;
`unlockStored` and its kin just push the snapshot. A sent payment's history
row names the payee's `reply` link as its courier, so the UI never offers
"Share the proof": the bot delivers.

The **pool**: the UI takes a request synchronously when the Request screen
opens, so the bot keeps three any-amount requests issued ahead and pushes
them. The app stamps an amount and message onto a pooled request itself
(`web/xdc/bech32m.mjs`, a small bech32m/TLV codec; address and `reply` kept),
so a new amount shows its QR at once, and asks the bot for a top-up as the
pool shrinks. Each pooled request is one more address of the wallet, issued
and saved like any other.

What the sandbox keeps the app from doing is stubbed on the app side: the
courier rendezvous, the courier menu, keyfile export and restore, the block
explorer, the BTC price (amounts show with `$`, without a fiat line). The
app's Copy may not work in Delta Chat Desktop, whose webxdc sandbox denies
clipboard permission; Share and Add contact hand their text to
`webxdc.sendToChat`, which opens the chat picker. See `web/README.md` for the
build.

## What the owner sees in the chat

Besides the app, the bot writes each wallet event as an ordinary message in
the owner's chat, so the chat keeps a log and Delta Chat raises its own
notification for each:

| event | message |
| --- | --- |
| a request arrives | Bob's wallet asks for 20 |
| the owner asks a contact | Asked Alice's wallet for 20 |
| the owner declines a request | Declined Bob's wallet's request for 20 |
| a payment's proof is delivered | Paid 20 to Alice's wallet |
| a coin is credited | Received 20 from Bob's wallet |

Each also sends the app an event, so an open app refreshes at once.

## Trust model

The protocol's own guarantees are unchanged by the frontend: a coin credits
only the holder of its address, a `CoinCode` alone credits nothing, and a
sender cannot spend twice. What the frontend adds is a machine that holds
spending keys and listens to a chat.

### Only the owner can spend, and only deliberately

- **One principal.** The first contact through the bot's invite (opened on
  the owner's machine during setup), or the contact behind `--owner-invite`,
  is pinned as the principal and its 1:1 chat as the owner chat. An unpaired
  bot's invite is printed and opened only on the owner's machine, so the
  race to join it is the owner's to lose. Re-pairing means deleting the bot
  state.
- **One app instance.** The bot reads status updates on the app message it
  sent last (`--resend-app` replaces it after a rebuild). A 1:1 chat has two
  parties, so every `req` there is the owner's or the bot's own (told apart by
  shape).
- **A spend is a tap.** A request from a contact lands in the inbox; the pay
  form shows its amount and details, and the slide-to-send is the
  authorization. Nothing but a `pay` call on that instance starts a payment.

### Counterparties are data

- A request from anyone goes to the inbox and nowhere else. Paying it is the
  owner's act; declining it tells the asker.
- A proof from anyone is credited if it verifies. A text message is read as a
  proof only when it is a long hex string; a file only when named
  `*.glassproof`.
- A `reply` link is followed only to deliver a proof for a payment the owner
  made against that request. An invite link is joined only when the owner
  forwards it into the owner chat.
- Spam: anyone who joins the bot's invite (which every request carries)
  becomes a peer and can put requests in the inbox, each one a notification;
  a proof that fails to verify costs the bot proof-service round trips. The
  demo has no rate limit or block list; one belongs in `on_incoming` and the
  inviter handler before this runs for anyone.

## Messages between bots

- **Request.** A text message: "Payment request for 20 (memo): <the bech32m
  string>". The receiving bot finds the request in any 1:1 message, with or
  without the `scsv:` scheme.
- **Decline.** A text reply: "Declined the request for 20."
- **Proof.** A file message: `coin-<id>.glassproof` holding the proof in the
  text form `deliver <id> <file>` writes (hex), with a line of text saying
  what it is and that `glass wallet receive <file>` credits it. A hand
  receiver saves the file and runs that.
- **Receipt.** A text reply: "Received N. Thank you!", or why the proof could
  not be credited, or that it waits for the ledger (the sender's anchor not
  chainable yet: `Error::Unattested`/`Pruned`; the demo does not retry those,
  the sender can resend).

Identity across messages is the request string for requests (paying one
removes it from the inbox; a repeat is not added twice) and the coin id for
proofs: crediting is idempotent (received coins live in a tree keyed by coin
id), so a resent proof is harmless.

## Flows

### Pairing with the owner

Two ways, both ending with the owner pinned as the principal and the
mini-app in their chat:

- **The owner joins the bot** (the app's way). The bot starts unpaired,
  fixes its invite link, and waits; the app opens that link in Delta Chat
  Desktop as `openpgp4fpr:` and the owner confirms the new chat. The first
  contact to arrive through the invite becomes the owner (`chat.rs`, the
  inviter arm); later arrivals are peers.
- **The bot joins the owner** (`glass-bot --owner-invite <link>`). The bot
  joins the owner's invite and pins the contact behind it.

Either way the first run creates the account on the chatmail relay
(`--chatmail`, a `dcaccount:` URL) and the wallet with the demo issuance
(`--mint`, 100 by default, as the web app does on creation). The owner then
opens the mini-app in the chat: balance and an empty history.

### Asking a contact

1. In the app, Request: an amount (and a message), then Ask, then a name.
2. The wallet task issues a fresh request and the chat side sends it to that
   peer's chat; the owner's log reads "Asked Alice's wallet for 20".
3. The other bot puts it in its owner's inbox and logs "Bob's wallet asks for
   20", which notifies the owner. Their app shows a banner with Pay.

### Asking someone who is not a contact

1. Request, an amount, Share, and a human chat with the payer.
2. The payer forwards that message to their wallet. Their bot reads the
   request, names the asker from its `reply` link, and continues as step 3
   above. Paying makes the two wallets peers.

### Paying

1. The owner taps Pay on an inbox banner (or pastes a request into Send),
   sees the amount and details, and slides to send.
2. The wallet task pays with a zero timeout (`pay`, `Destination::FileDownload`):
   one coin, one sigil, published, preconfirmed on the publisher's receipt.
   It records the request's `reply` link against the payment id and drops the
   request from the inbox.
3. The 4 s cycle ratchets once the sigil lands; the payment is confirmed.
4. The cycle hands the proof (`coin_proof_for`) to the chat side with the
   link. The chat side sends it to the peer behind that link, or joins the
   link and sends when the handshake completes, then has the wallet mark the
   payment delivered (`deliver(FileDownload)`); the log reads "Paid 20 to
   Bob's wallet".
5. The payee's bot credits it, logs "Received 20 from Alice's wallet" for its
   owner, and answers with a receipt.

### An unsolicited proof

Credited, logged and receipted like step 5 above.

## Online requirements and recovery

The payer's bot stays online from the owner's tap through publication, the
ratchet and sending the proof. The payee need not be online: the relay holds
the proof, and requests wait in the relay for an offline bot the same way.

- **The bot dies between publish and ratchet.** The keyfile holds the signed
  sigil and the receipt. On restart the cycle ratchets, finds the confirmed
  payment with no proof sent (bot state), and delivers.
- **The proof message was sent but the bot died before marking.** The payee
  gets the proof twice; the second is harmless and receipted as already
  credited.
- **A second payment is tapped while one is pending.** The wallet refuses
  with "the previous payment is not in the ledger yet…"; the app shows the
  error and offers to queue the payment, as it does with the courier.
- **Publish failed** (publisher unreachable). The coin stays made and
  unpublished; the cycle publishes it when the publisher answers.
- **App calls made while the bot was down.** Status updates persist; on
  start the bot reads every update past the last serial it handled and
  answers them.

## Privacy

Inside a 1:1 chat everything is end-to-end encrypted between the two Delta
Chat accounts. A coin proof reveals to the payee what the protocol already
tells a payee. Relays see envelope metadata.

Two things are new relative to the protocol's own privacy. Diversified
addresses make every request unlinkable, but the bot's invite link, carried
in every request, is one stable pseudonym: every payee can tell that two
requests came from the same bot, and the relay sees it talk to all of them.
And the app's status updates and the owner's log travel the same path as
messages: they carry balances, history and counterparties' names, encrypted
to the owner's account only.

## Setting up your wallet

The bot ships as a desktop app, **Shielded Wallet** (`desktop/`, Tauri; see
its [README](../desktop/README.md)), for people who should never see a
terminal:

1. Download and open the app. It creates the bot's chatmail account and the
   wallet, and shows one button: **Connect to Delta Chat**.
2. Click it. Delta Chat Desktop comes to the front asking to start a chat
   with "<Name>'s wallet". Say yes. The first contact to join the bot's invite
   becomes its owner, and the mini-app lands in that chat. (If Desktop does
   not open, the window shows the invite to paste into Desktop's QR dialog.)
3. From then on the app is a menu bar / tray item that starts at login, so
   the wallet is up before Delta Chat is. Its menu has the status, Open Delta
   Chat, Backup words (the 12 words, shown only there), Node settings and
   Quit. Everything about money happens in the mini-app.

The app runs the same bot through the library in `crates/chat-bot`, with the
mini-app embedded (`embed-xdc`), the node from `config/mutinynet-wallet.toml`
by default, and its files in the app data directory.

## Hosting the bridge demo

Two processes on one small Linux host, both from
[the deploy workflow](../.github/workflows/deploy.yml) with units in
[`deploy/`](../deploy):

- **The node**, `glasscoins-node.service`: one `glass node` on the deploy
  config (`deploy/glass_coins.toml`), which settles on Mutinynet and keeps
  its data under `/var/lib/glasscoins/node`, so a restart resumes. (The
  local `glass_coins.toml` uses the in-memory DA: every restart is a fresh
  chain, and every wallet made before it stops verifying.)
- **The bridge**, `glasscoins-bridge.service`: `glass-bridge` on the same
  config, proxying the node's localhost services, with its Delta Chat
  account in `/var/lib/glasscoins/bridge/dc` (kept across deploys; made on
  the chatmail relay on the first run, the name and relay settable in
  `/etc/glasscoins/bridge.env` as `BRIDGE_NAME` and `BRIDGE_CHATMAIL`) and
  the mini-app at `/opt/glasscoins/bridge/shielded-wallet-bridge.xdc`,
  built with `--chain test` for that chain. It needs outbound internet to
  the relay and nothing inbound; its join-link page, on `127.0.0.1:8142`, is
  served by Caddy under `/wallet/` for a screen or a phone.

The mini-app needs no hosting: Delta Chat delivers it. To move a bridge
that already has owners from one machine to another, copy its account
directory once (`.data/bridge.dc` here) to `/var/lib/glasscoins/bridge/dc`
and run it in one place only; a fresh account is a new bot that knows no
one, and every owner joins again. The deploy restarts the bridge on every
run, and the node only when its binary, config, key or unit changed;
owners' apps keep working across that; a newer mini-app reaches an owner
only in a fresh chat (Save wallet backup, leave the group, tap a link,
Restore from backup in the new app). At a start the bridge
reads every app's update stream, every instance in a chat, so the keys
each wallet holds are known before the first relay.

## Running the demo from the command line

Three owners (Alice, Bob, Charlie) in Delta Chat Desktop, a bot each on the
same machine, one local node.

The `deltachat` crate builds SQLCipher and OpenSSL from source on the first
build (a C compiler and perl; several minutes).

```sh
cargo build --release                      # glass and glass-bot
cd web && npm ci && npm run build:xdc && cd ..   # web/dist-xdc/glass-wallet.xdc
cp config/glass_coins.example.toml glass_coins.toml
./target/release/glass node                # memory DA, a block every 2 s
```

In Delta Chat Desktop add a profile per owner (Add profile → Create new
profile), and let the owners add each other (an invite link, pasted in the
QR dialog), so they have human chats to share requests in. For each owner,
copy the profile's invite link (QR code → copy) and start a bot:

```sh
./target/release/glass-bot --name "Alice's wallet" \
    --keyfile .data/alice-bot.bin --dc-dir .data/alice-bot.dc \
    --owner-invite '<Alice's invite link>'
```

Each bot creates its chatmail account, joins its owner, sends the mini-app,
and prints its address and invite link. Then:

1. Bob opens his app: Request, 10, Share, the chat with Alice.
2. Alice forwards Bob's message to "Alice's wallet". She is notified "Bob's
   wallet asks for 10"; in her app she taps Pay and slides.
3. Within a few seconds Alice's history shows the payment completed and her
   log reads "Paid 10 to Bob's wallet"; Bob's reads "Received 10 from Alice's
   wallet".
4. From now on Bob and Alice are contacts: either asks the other with Request
   → Ask, no human chat involved. Add contact pairs two wallets without a
   payment.

The flags take `--config` for another `glass_coins.toml`, `--chatmail` for
another relay, `--peer Name=<link>` to pair at start, and `--resend-app` to
send a rebuilt mini-app; on a second run only `--keyfile` and `--dc-dir`
matter, the rest is in the bot state. Deleting the keyfile and its
`.bot.json` gives a fresh wallet on the same bot account; deleting the
`--dc-dir` too gives a new bot that knows no one.

The same `.xdc` runs in Delta Chat Android: the owner profile on the phone,
the bot wherever it is.

## Bridge variant

The other way to run the wallet: **nothing installed**, the wallet inside the
mini-app, and a **stateless bridge** bot (`crates/bridge-bot`, `glass-bridge`)
that anyone can host. A person taps the bridge's invite, Delta Chat opens a
chat with it, the bridge makes a group "Shielded Wallet" of the two of them
and sends the bridge build of the mini-app (`web/dist-xdc-bridge`) into it,
and Create makes a wallet inside the app.

- **The wallet lives in the app**, in its browser storage on the device
  that holds it, and a copy sealed under the 12 words travels in the app's
  own update stream (see "One wallet on several devices" below). The bridge
  keeps no state of its own: no keys, no wallet and no bookkeeping file.
  As a member of the chat its Delta Chat account receives the sealed
  copies as it receives every update, and cannot open them. Which calls it
  has answered, which chats it is in and who is behind an address it reads
  from its own Delta Chat account.
- **The wallet's chat is the owner's.** The app message sits in a group of
  the owner and bots, so it belongs to no bridge: the owner can add a bridge
  to the group or remove one, and the chat and the wallet stay when a bridge
  goes away. The bridge makes the group on first contact (and says so in the
  owner's own chat with it); an owner can make one themself and add bridges
  to it. A bridge added to a group with one person in it adopts the latest
  app there from any bot, or sends one. Whatever the owner forwards to their
  wallet, a card, a request or a proof, reaches it from either chat, the
  group or their 1:1 chat with the bridge.
  `/wallet` in either puts the app into the group when it has none, and
  moves a wallet from before groups, still in the 1:1 chat, into one. Each
  app message is a wallet of its own, so a wallet chat holds one: asked
  for another there (`/wallet`, or the app's `refresh` call), the bridge
  says where the wallet is, that a fresh wallet comes only with a fresh
  chat (leave the group, tap a link), and that Restore from backup brings
  an older wallet into the app. Older instances left in a chat from before
  this rule are read all the same, each for the keys it holds.
  A relay finds its owner by address among the people who share a chat with
  the bridge, a wallet group or a 1:1 chat (someone who came through a card
  or page link never wrote to the bridge, so a wallet group is all they
  share). The relay's `to_key` then picks, among an owner's wallets (fresh
  apps, older groups kept), the app whose wallet holds that key, known from
  its own relays, cards and links: a payment to a card from an older wallet
  lands where it can be redeemed. A relay whose `via` is this bridge's own
  invite, for someone with no wallet here, is refused rather than joined.
- **Network by proxy.** The sandbox has no network, so the app's `fetch`
  calls to the node (publisher, vRPC, archive, validator) go to the bridge as
  status updates (`{"req", "call": "http", "method", "url", "body"}`) and the
  bridge makes them, against an allowlist from its `glass_coins.toml`, and
  answers `{"res", "ok": {"status", "body"}}`. The wasm wallet is unchanged.
- **Relay by address, sealed.** Requests carry record 11 `chat`, the
  payee's Delta Chat address, and record 9 `reply`, the invite link of the
  **bridge** that reaches them. A request, proof, contact card or ask goes
  `{"call": "relay", "to": <address>, "via": <bridge invite>, "payload":
  {"kind", "from_key", "box"}}`. Only `kind` is in clear (`request`, `proof`,
  `ask`, `card`); `box` is the payload encrypted by the app to the recipient's
  messaging key. The bridge finds its chat with that person and pushes the
  payload into their app, with a clickable line that names only the kind
  ("Alice sent you a payment request", "Alice paid you"). When the recipient
  is on another bridge, this one joins `via` (SecureJoin, like the bot
  variant's `reply`) and hands the sealed payload over as a text message
  `glass-bridge/1 {to, from, name, payload}`; the other bridge pushes it on.
- **A messaging key per wallet.** The seed derives one more secp256k1 key
  (`H(0x08 ‖ seed)`, the same key the web wallet's account backup uses; see
  [chat wallet requests](protocol.md#chat-wallet-requests)) that never spends: it signs
  requests (records 13 `key` and 15 `sig`, BIP340 over the other records) and
  agrees ECDH secrets for the relay boxes (HKDF-SHA256, AES-GCM, in the app).
  The payer's app refuses a request whose signature fails or whose key is not
  the one on file for that contact; a card for a new contact is trusted on
  first use, through the humans' own encrypted chat.
- **Contacts** are cards: `Shielded Wallet contact: Alice <addr> <request>`,
  sent as a picture, the line in a QR code (a 1-bit PNG the app writes from
  the QR's module model, with no canvas: Desktop paints canvases wrong on
  some Macs), with a caption saying to forward it to one's Shielded Wallet
  and, for a reader who has none yet, a link to tap. That link is a wallet
  group's: the app asks the bridge for one (`link`, with the card line),
  the bridge takes a group made ahead (see below) and keeps the card line
  in that group as a message of its own (`glass-bridge/offer …`; a member
  joining later never receives it, and the bridge reads its own history,
  so it holds across restarts and repeated joins), and whoever joins
  through the link gets the app posted into the group and the sender
  pushed in as a contact; their app sends its card
  back once the wallet is made (a push before then waits). Someone who has
  a wallet already and taps it is taken out of that group and gets the
  contact in their own app instead. The bridge's own invite is the link
  only when it has no group to give. The bridge reads the QR out of a forwarded picture
  (`rqrr`; a JPEG recoding by the sender's Delta Chat still reads, see the
  fixtures under `crates/bridge-bot/tests`), and a text card still parses.
  No scanning is involved: a mini-app gets no camera, so the forward is the
  scan. The request is a signed any-amount one and carries the rest,
  the messaging key (13), the bridge's invite (`reply`) and the address
  (`chat`), so the card names nothing twice; `parse_card` reads them from
  it. The app mints its own card from the bridge's first push (address,
  name, invite), so Add contact opens the chat picker at once with no round
  trip; the bridge's `card` call mints one for an app no push has reached,
  with `key=` and `bridge=` as fields and no request. Add contact shares the
  card into a human chat, the other owner forwards it to their Shielded
  Wallet chat, the bridge pushes it into their app, and their app sends its own card back,
  sealed, every time: a forwarded card is a person asking to pair, and the
  wallet behind it may be a fresh app on a known key (after `/wallet`, or
  restored from an older backup) with no contacts of its own. Forwarding is
  the one flow: there is no `mailto:` form of the card.
- **A card outlives the wallet that made it.** A card link, or a card kept
  in a chat, names the key of the wallet that minted it; the owner may have
  a newer one since (a fresh app, a fresh group). Two things keep such a
  card from pairing the reader with nobody:
  - The bridge hands out the owner's current card. When someone comes
    through a card's link, or forwards a card, the bridge looks at the
    owner's newest wallet app (the one a relay would reach) and pushes its
    latest link's card instead, or a card for the latest key its calls
    showed (`newest_card`). The saved card goes when it has that key or the
    bridge knows of nothing newer.
  - The wallet pairs from a card it cannot open. A sealed card that does
    not open was sealed to a key this wallet does not hold; the sender's
    address and key travel in clear beside it, so the sender becomes a
    contact anyway, marked `unproven`, and the wallet's own card goes back
    under that key. The sender's wallet sees a known contact on a new key
    and sends its card again, once; that one opens and brings the spare
    request. An `unproven` key never moves a contact to another address,
    and the first box from the sender that opens under it clears the mark.
- **Starting over means leaving the group.** Deleting a chat is local to a
  phone: the owner stays a member, so the bridge still takes that group
  for their wallet, and a card link they tap next only adds the contact
  there, which brings the chat back on the phone without the app message
  they deleted. Leaving the group is what the bridge sees: it forgets the
  wallet at once (`ChatModified` with no owner left), and the next card
  link gives a fresh group. The app message in every group says so.
- **Joining with no word to the bridge.** With `--listen <addr>` the bridge
  serves a page (`/`) that hands out join links: it keeps `--pool` lobbies
  made ahead, each with a join link of its own, and shows the first one as
  a QR and an "Open in Delta Chat" button, moving to the next once someone
  has joined (`/link` is the current one as JSON). A lobby is a broadcast
  channel of the bridge's ("Shielded Wallet link", `create_broadcast`,
  `get_securejoin_qr` for it): whoever joins sees the bridge alone and
  never another joiner, since a channel's subscribers are not shown one
  another, and a card's lobby holds the card as the bridge's own message,
  which no later subscriber receives. The join is a SecureJoin handshake
  with the bridge underneath, but no chat with it opens: the bridge takes
  the joiner out of the lobby at once, makes them a "Shielded Wallet" group
  with the app in it (or, for someone with a wallet, only adds the card's
  owner to it) and tells the app whose it is. A link serves any number of
  people, one at a time or at once. No one can delete a chat on another's
  device, so the lobby stays in the joiner's list after their removal;
  just before it, the bridge posts "Your wallet is in the "Shielded
  Wallet" chat. You can delete this one." into the lobby, which reaches
  only those subscribed at that instant and names no one. Links of wallet groups from before lobbies still work:
  a join there moves the person to a group of their own, in view of that
  group's owner. A newer build reaches an existing owner only in a fresh
  chat, as above. The bridge's own contact invite still works for those
  who have it. Because a link names one lobby, one printed QR for
  a room does do: the page, or a screen showing it, is what people scan.
- **Several bridges, one wallet.** The owner can put two or more bridges in a
  group with themself. Every bridge sees the app's calls and every other
  bridge's answers in the same update stream, so a call is answered by the
  first bridge to see it and skipped by the rest; one bridge going down costs
  nothing. A bridge accepts a group only when exactly one member is a person.
- **One wallet on several devices.** Delta Chat syncs a chat's messages
  and status updates to every device of a profile, but an app's own
  storage, where the wallet keeps its seed and state, is that device's
  alone. So the device holding the wallet writes a sealed copy of it into
  the app's update stream after every change (`client/src/wallet-sync.js`;
  the driving code is the sync section of `client-wallet.js`): the keyfile
  and the app's state beside it (what a backup carries, less staged
  pushes), gzipped, then AES-GCM-256 under HKDF-SHA256 of the 12 words, as
  `{ sync: { v, z, box } }`. The words carry 128 bits, so no slow password
  hash is needed. The bridge ignores these updates.
  - *Opening on another device.* The same app message on a second device
    sees sealed copies in its stream (`walletSynced` in
    `bridge-transport.js`) and holds no wallet: the first screen leaves
    Create out and asks for the 12 words (`unlockSynced`), which open the
    newest copy and make it this device's wallet. `createWallet` refuses
    there, so no second wallet is made on the chat's address.
  - *One device works at a time.* Opening the app claims the wallet: a
    sealed `claim` naming the device, ordered by time then device id. The
    device that held it, if its app is open, finishes what it is doing,
    writes a last copy marked as a handover to the new claim, and becomes a
    follower that shows each new copy as it comes ("In use on your other
    device", with Use here). The new holder waits up to four seconds for
    that handover before it works. Anything that changes the wallet on a
    follower (pay, request, a card) takes the wallet over first. Only the
    holder runs the background cycle and handles the bridge's pushes. A
    copy written under an older claim after a newer one exists is a fork
    and is passed over.
  - *Pushes are handled once.* A copy records how many bridge pushes its
    writer had heard and which of those it had not handled yet, and the
    app keeps the latest handled pushes by content hash. A device taking
    over handles only the pushes after that point, plus those listed, less
    any already handled. Pushes are counted in stream order, which is the
    bridge's sending order on every device.
  - *Limits.* Two devices acting in the same few seconds can still fork the
    wallet. The handover makes that rare, since an app runs only while
    open. A copy is a few kilobytes and the stream keeps every one, so a
    long-used wallet's stream grows. A copy over the host's update size
    limit is not written and the app says so. Delta Chat's setting to
    delete old messages would take the stream, and the copies with it.
  An app message from before copies existed shows a wallet at work but no
  copy (a card minted, a relay sent; `walletElsewhere`): there the first
  screen still says the wallet is on another device and offers only
  Restore from backup.
- **Backup is a file in Saved Messages; the bridge holds none.** Received
  coins live only in the wallet state, so the 12 words alone do not restore
  a balance without the chat's copy. The backup is for losing the chat
  itself, so Activity asks for one once, after the first payment, not
  after every payment. Save backup encrypts, under a key derived from the words
  (PBKDF2-SHA256, AES-GCM), a JSON envelope of the keyfile and the app's own
  state beside it: contacts with their spare requests, which request each
  sent payment paid (so a restored app can still hand its proof over),
  pending payment delivery records and incoming updates, payments received
  but not yet credited, open asks, the inbox and the requests issued. The
  keyfile and app state are captured under one wallet lock. Staged incoming
  updates lose their old webxdc serials in the backup, since the restored
  app has a different update stream. A bare keyfile, the older form, still
  restores, and so does a keyfile in the format apps wrote before keyfile
  format 10 (in a backup, in the chat's copies, or in the app's own
  storage): it opens as the same wallet and is saved in format 10 from then
  on ([wallet](wallet.md)). The file goes to the host
  (`webxdc.sendToChat`), which a phone drafts into Saved Messages and a
  computer sends to a chat picked in the main window: the bridge is never
  given it. Restore, in the app or on a fresh app's first screen, takes the
  words and then the file, picked from Saved Messages through the host
  (`importFiles`), since an app reads no chat itself. The decrypted
  keyfile is imported as bytes: in Desktop's app window, wrapping it in a
  Blob to read it back killed the window's process, leaving a white
  window with the restore done. Each restore step is written to storage
  first, so an app a host kills mid-way says on its next open where it
  stopped. A wallet just made
  shows its 12 words before anything else, to write down or send to Saved
  Messages the same way (the sandbox's clipboard copies nothing); Backup
  shows them again.
  The app remembers how many transfers the wallet had at its last backup
  (`glass_backup_mark`): with transfers and no backup, or transfers since
  it, Activity shows a banner ("No backup of this wallet yet", "Backup is
  3 payments old") with Save wallet backup on it, one tap, no hold; the
  word after replaces it until dismissed. Restoring picks the file through
  the host's picker (`importFiles`), a plain system picker that does not
  see Delta Chat's attachments: the file has to be saved out of Saved
  Messages first, which the Restore texts say.
- **The corners.** On every tab the frame's top left holds the Backup key
  (held for a second, as before: the words, Save backup, Restore, Fresh
  app) and its top right the Contacts menu, except on Send, whose own
  person button beside the field picks whom to pay, and Request, whose own
  person button picks whom to ask. On Activity each name has Pay and Ask.
- **Request is shaped like Send.** The mini-app's Request page is
  `AskFlow`: the person button at its top right picks whom to ask, the
  pane names them, the amount goes on the pad (typed on a keyboard where
  there is one), and the Ask button ("Ask Bob" once Bob is picked; a
  button of its own size rather than Send's slider, since asking spends
  nothing) sends the request to their wallet, then Activity shows it as
  Asked; tapped with no one picked, it says "Select a contact". Message adds a line; History lists requests both ways. A
  request reaches someone only as a contact: there is no sharing of a
  request into a chat. No QR, since no mini-app can scan one; the
  browser wallet keeps its own Request page.
- **Three lists.** Activity shows everything by time: payments sent and
  received, requests other wallets sent this one (each row with Pay and
  Decline; one not signed by a known contact says so and cannot be paid),
  and requests this wallet issued or sent a contact, with how much of each
  was paid. Request's History shows both directions of requests; Send's
  History (its foot, History/Back as on Request) lists this wallet's sends. An ask sent to a contact is
  kept as one of this wallet's requests, paid as payments to its address
  arrive. Rows name their other side by themselves: a received payment
  landed on a diversified address this wallet handed a contact (in a card
  sent back, an ask, or an answer to theirs; `glass_chat_given`), so it is
  "Received from" them, and a sent one is "Paid" the payee of the request
  it paid. A payment to an address from a card shared into a chat stays
  unnamed: whoever forwarded it is unknown here. Nothing is named by hand.
- **Amounts on a touch screen.** The mini-app types an amount into the
  figure from a keyboard, which a phone has none of: where the pointer is
  coarse it shows the number pad on Send, and on Request a tap on the
  figure opens the pad, Done making the request, as in the browser wallet.
  Send's list of sends is shown only where there is no pad, since a phone
  has no room for both; Activity has them all.
- **Send pays a contact or a request from Activity.** The chat wallet's
  Send has no request box: the person button at its top right opens the
  contact list (with Add contact when it is empty), and a request another
  wallet sent is paid from its row in Activity, which opens Send with it.
  The pane says which payee is chosen. The browser wallet's box, paste,
  scanner and invite are not there: a mini-app gets no camera nor a
  reliable clipboard, and the card does what the invite did.
- **Tests.** `npm test` in `web/` drives this flow end to end in Node
  (`web/test/`): Alice's and Bob's apps as worker threads running the real
  wallet module and wasm with the browser globals stubbed, a bridge in the
  main thread answering `me`, `http` (proxied to the local node) and `relay`
  as the Rust bridge does, cards forwarded as `contact` pushes, an app's
  own updates kept in its stream as a host keeps them. One scenario
  pays and expects the proof handed over within seconds while the payer's
  app is open; another closes the payer's app the instant the slide is
  done, checks the payee gets nothing, reopens it and expects the hand-over
  then; one restores a backup into a fresh app; one opens Alice's app
  message on a second device (her stream, empty storage) and expects no
  wallet to be made there. These found the hand-over gap the Rust unit
  tests could not see. `test/sync.test.mjs` runs Alice's laptop and phone
  on one stream: the phone opens the wallet with the words and takes it
  over without sending Bob's card answer again, a payment in is credited
  once and shown on the laptop, and paying from the laptop takes the
  wallet back. `test/wallet-sync.test.mjs` checks the sealing, the claim
  order and which copy is newest. The test files run one at a time
  (`--test-concurrency=1`), since a file that starts the local node stops
  it at its end.
  Offline WASM tests also close a wallet while publication waits for a
  response, reopen it with the saved keyfile, and check that its original
  recipient route is recovered without creating another transfer. Another
  test receives a proof while the wallet is locked, closes the app, then
  reopens it and checks that the proof reaches the pending-proof list.
  Small storage tests exercise interrupted push handling and replay.
  The offline guard tests (`node --test test/pay-to.test.mjs` in `web/`)
  exercise the production contact-payment functions with mocked storage,
  request verification and submission. They check that an outstanding ask
  blocks a second send without consuming a fresh spare, its late answer
  pays only once, and expired or other-contact asks do not block a spare.
- **A payment just made is chased to its hand-over.** The payee's wallet
  gets the proof only once the ledger holds the publication, the payer's
  wallet has ratcheted on it and a cycle has relayed the proof; the
  background cycle runs every 20 s and only while the app is open. So after
  a slide the app runs a cycle at once and every few seconds until the
  payment is `delivered` (two minutes at most), under a banner saying to
  keep the app open a moment. A payment left behind by closing the app is
  handed over by the first cycle of the next open: the payee sees nothing
  until then.
- **Delivery routes survive interrupted sends.** Before starting a payment,
  the app saves its signed requests with the wallet's current history
  position in `glass_payment_routes`. The wallet service then persists its
  transfers before publishing. Whether publication returns, fails, or the
  app closes, recovery matches the new transfers by position, destination
  and amount and records the requests by transfer ID in
  `glass_paid_requests`. The background cycle uses those requests to relay
  confirmed proofs. A record that does not match the wallet is refused;
  recovery never creates another payment. Both records are part of backup.
- **Incoming updates survive an interrupted open.** The app stores each
  bridge push in `glass_chat_pending_pushes` before advancing
  `glass_push_seen`. It removes the stored push only after handling it. A
  crash during decryption or proof storage, or a failed reply to an ask,
  leaves the push for a later drain; replay of the same serial does not add
  a second copy. The staged queue is included in backup. A request already
  linked to a sent payment is not offered again when replayed.
- **A contact is paid while their wallet is closed.** Every card carries a
  standing any-amount request of its issuer (`pay=` on the text card,
  `request` in the sealed one), signed by their key. Pay takes that spare
  and pays it at once, no round trip; the spare is used once, and the
  payee's app, when it credits the proof, sends a fresh one back in a sealed
  card. Without a spare, Pay asks their wallet for a request and waits a
  minute and a half for the answer; an unanswered ask stays open for half an
  hour, so a late request still pays the asked amount by itself, and a
  second slide for the same contact meanwhile is refused rather than paying
  twice, even if a fresh card has refilled their spare in the meantime.
  The outstanding ask is checked before taking a spare, leaving that spare
  untouched for a later payment. Pushes are handled in order, so a card and
  an ask replayed together land the key before the ask is judged by it.
- **A person is their key, not their address.** Delta Chat keeps a contact's
  key when their address changes (a move to another chatmail relay), so a
  card or request naming the old address would reach nobody. A relay names
  the recipient's messaging key too (`to_key`), and the bridge, which sees
  every `from_key` in clear and every key handed to `card`, finds the owner
  behind a key when the address no longer resolves. An app whose owner moved
  is pushed `{me}` again with the new address, and an app that hears from a
  known key at a new address moves that contact to it.
- **A proof is never dropped.** A relayed proof can reach the payee before
  its coin's publication has landed, or while the node is out of reach, and
  the wallet refuses it for now. The app keeps it (`glass_chat_proofs`),
  shows "X's payment is on its way", and tries again every background cycle
  and at open; after the first retry the banner also shows the last refusal.

What a person notices against the desktop app: payments complete only while
the app is open (the app holds the keys; each network call is a round trip
through the relay, a few seconds, or sub-second over a webxdc realtime
channel once added); a received coin is credited when the app is next
opened, though "incoming, preconfirmed" shows at once; one device works at a
time, and another opens the wallet with the 12 words; and devices need only
internet to the chatmail relay, never a route to the node.

### What a bridge can and cannot do

A bridge is honest-but-curious at worst and the design assumes no more of it.
It **cannot** spend (no keys), forge a request or a card (both carry the
issuer's signature or key, checked in the payer's app), read a relayed
request, proof, ask or card (sealed to the recipient's messaging key), or
alter one (AES-GCM authenticates). It **can** see which address talks to the
node and when, which sigils and proofs each app submits through its proxy,
who relays what kind of payload to whom, and when a wallet changes and how
large its sealed copies are, which its account keeps as any chat member
does; and it can drop or delay anything;
a second bridge in the group removes the last point. Hiding which user
submitted which sigil from the proxy would need mixing, out of scope.

### What a chatmail relay could take over

The bridge is a network proxy with a relay bolted on. The relay half exists
only because a webxdc app cannot message another chat without a human's
click: a sealed payload is an ordinary end-to-end encrypted message, queued
by chatmail while the recipient is offline, and would need no bot, and no
cross-bridge hop, if the app could address a counterparty's wallet instance
directly (a shared app instance in the two humans' chat already exchanges
status updates through chatmail alone, at the cost of one wallet state per
counterparty). The proxy half cannot move to a mail relay: something with a
network must fetch from the node. Cards could be built in the app from
`webxdc.selfAddr` and `selfName`; the clickable lines need a chat member.

## Open questions

- **Group chats between people.** Requests in a room are the obvious use
  (splitting a bill). Proofs must still go 1:1. Deferred.
- **Rate limits, mutes and blocking** for peers that spam requests or send
  proofs that fail to verify.
- **Latency.** A status update is a message through the relay; a round trip
  takes a few seconds. Requests are now made in the app, but paying and the
  inbox still wait on the relay; webxdc realtime channels would cut that.
- **Where the bot runs.** A bot the owner installs keeps the keys with the
  owner; a hosted one is custodial. Folding the wallet into a Delta Chat
  client, or giving webxdc apps network access, would remove the bot.
- **Multiple devices.** The owner's second device is another Delta Chat
  client of the same account; webxdc updates reach every device, so the
  mini-app works on both. A second bot is a second wallet.
