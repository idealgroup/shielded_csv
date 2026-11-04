# Telegram wallet: a Mini App and a blind relay bot

The chat wallet's app ([chat wallet](chat-wallet.md), bridge variant) built as
a Telegram Mini App. The wallet runs inside the Mini App and calls the node
itself; a small relay bot carries sealed messages between Mini Apps and tells
people when something arrived. Read before changing `web/telegram/`,
`crates/tg-relay`, or the Telegram paths in `web/client/src/client-wallet.js`.

The same caveats as the rest of this repository apply: proofs are stubs,
coins come from demo issuance, and this is unaudited software for test funds
only.

## Parts

- **The Mini App** (`web/telegram/`, built by `npm run build:telegram`): the
  chat wallet's screens and wallet code, opened from the bot's menu button or
  a `t.me` link. `web/telegram/host.js` stands in for the Delta Chat host: it
  gives the app the same transport (`globalThis.glassBridge`) and host
  (`globalThis.webxdc`) the chat app has, built on Telegram's APIs. Node calls
  go straight to the node's HTTPS services; nothing is proxied.
- **The relay bot** (`crates/tg-relay`, `glass-tg-relay`): an HTTP service for
  the Mini App and a Telegram bot. It keeps a mailbox of sealed messages per
  Telegram account until that account's app collects them, sends a
  notification with an Open wallet button ("Alice paid you": the sender's
  Telegram name and the message's kind, never an amount), and runs
  Telegram's contact picker. It never sees a wallet key, a request, an amount
  or an address. Its only state is the mailboxes file: messages not yet
  collected, and the counter that numbers them.

## Where things live

| What | Where | Notes |
|---|---|---|
| The 12 words | SecureStorage, `glass_words` | iOS Keychain, Android Keystore. Where a client has no SecureStorage (Desktop, Web), DeviceStorage, and the app says so. |
| The wallet and the app's state | localStorage while open, mirrored to DeviceStorage `glass_local` | Encrypted (AES-GCM) under a key derived from the words. The mirror is rewritten after every change and read back before the app starts. |
| The wallet's copy for other devices and recovery | CloudStorage | The chat wallet's sync entries (claims and snapshots, `web/client/src/wallet-sync.js`), sealed under the words, split into 4096-character values. The last few claims and snapshots are kept. |
| Messages between wallets | The bot's mailbox | Sealed between the two apps; removed once handled. |

CloudStorage is Telegram's per-user, per-bot store on its servers, so the copy
reaches every device of the account. A new device opens the wallet with the 12
words, as the chat wallet's second device does; one device works at a time,
and opening the app on another claims it (the chat wallet's rules).

## Flows

**Setting up.** Bot → Start → Open wallet → Create. The words go to
SecureStorage, the wallet to DeviceStorage, the first copy to CloudStorage.

**Adding a contact.** In the app, Add contact asks the bot for Telegram's
contact picker and closes; the bot's chat shows a Choose contact button
(`KeyboardButtonRequestUsers`). The picked person's Telegram id reaches the
bot, which puts it in the chooser's mailbox. The two apps then pair through
the bot without showing it a wallet key:

1. The chooser's app sends `hello` with a one-time P-256 public key.
2. The other app answers `hello_card`: its own one-time key and its card
   (wallet messaging key and a standing request), sealed under the ECDH
   secret of the two one-time keys.
3. The chooser's app opens it, keeps the contact, and sends `hello_done`: its
   own card sealed the same way.

Names come from Telegram (the bot sets `name` from the sender's account). A
person who never started the bot cannot be messaged by it; the chooser is told
so, with the bot's link to pass on. The bot is trusted not to swap the
one-time keys (an honest-but-curious relay, as the Delta Chat bridge is).

**Paying a contact.** Send → contact → amount → slide. The app pays a standing
request from the contact's card (or asks for one) and publishes to the node.
As soon as the publisher's receipt is in hand (its promise to publish, a few
seconds in), it relays a sealed heads-up, `pending {amount, ref}`: the payee
is told "Alice is paying you" and sees the payment as Incoming, outside the
balance. Once the payment is on the ledger (a Mutinynet block, about half a
minute) the app relays the proof, carrying the same `ref`; the payee taps
"Alice paid you", or opens the app later, and is credited.

**Asking for money.** Request → contact → amount → Ask. The payer's app
shows the request in its inbox with Pay.

**A new device.** Open wallet on it, enter the 12 words: the newest copy comes
from CloudStorage.

## The relay bot's interface

Every call carries the Mini App's `initData` in `X-Telegram-Init-Data`; the
bot checks its signature (HMAC-SHA256 under `HMAC-SHA256("WebAppData",
token)`) and takes the caller from its `user`. Addresses are `tg:<user id>`.

| Call | Does |
|---|---|
| `POST /relay {to, payload}` | Adds `{id, from, name, payload}` to `to`'s mailbox and notifies them (`notice` in the crate: the same text to the same person at most every 30 seconds; none for the last step of pairing). `payload` is at most 16 KiB. |
| `GET /inbox` | The caller's mailbox, oldest first. |
| `POST /ack {ids}` | Removes handled messages from the caller's mailbox. |
| `POST /pick` | Sends the caller the contact picker in the bot's chat. |

Relayed payloads carry no wallet key: the receiving app knows the sender's key
from the contact list and fills it in before opening the box.

**How a request names its payee.** The request format
(`crates/wallet/src/request.rs`, record 11) takes only an e-mail-shaped
address, and record 9 only a Delta Chat invite link. Rather than change the
format, a Telegram request names its payee `<id>@telegram.invalid`, which no
mail system can deliver to, and carries no invite link; the host relays to
`tg:<id>`. A Delta Chat wallet paying such a request cannot hand the proof
over (the two apps share no channel). Note that `stamped` in
`client-wallet.js` falls back to the unsigned request when signing fails, so
an address the format refuses shows up only as a payment whose proof is never
relayed.

## Who sees what

- **Telegram** reads the bot's notifications, which say who pays, asks or
  adds whom (no amounts), and sees which accounts open the Mini App. It
  holds the CloudStorage copy, sealed, and the words in SecureStorage are on
  the device only.
- **The relay bot** sees which Telegram accounts send what size of message to
  which, and when, and who picked whom as a contact. Not wallet keys, requests,
  amounts or addresses.
- **The node** sees the network addresses its calls come from.
- The Mini App is loaded from its host on every open: whoever controls that
  host or its domain can change the code. For more than test funds, releases
  would need to be verifiable.

## Trying it

- `npm run build:telegram -- --relay <relay URL> --bot <t.me link>` in `web/`
  builds `dist-telegram/`; `--dev` adds a fake of Telegram's script
  (`web/telegram/dev/`) so the page runs in a plain browser with one fake
  account (the relay bot refuses its unsigned initData).
- `web/test/telegram.test.mjs` (part of `npm test`) runs two Mini Apps, the
  real relay bot pointed at a fake Bot API, and the local node: pairing
  through the picker without a wallet key reaching the bot, a payment, a new
  device from the cloud copy, and a page whose storage the client cleared.
  It builds `glass-tg-relay` when no binary is found (`TG_RELAY_BIN` names
  one).

## Where it runs

- The Mini App: GitHub Pages, <https://ideal.group/test_tg_shielded_wallet/>,
  from the repository `idealgroup/test_tg_shielded_wallet`, which holds build
  output only (`npm run build:telegram` here, copied there and pushed). It is
  a repository of its own because a repository has one Pages site, and this
  one's publishes the spec book from `main`.
- The relay bot (`@test_shielded_wallet_bot`) and the node: the chat-demo
  server, behind `https://2-29-129-43.sslip.io` (`deploy/telegram.caddy`,
  imported by the Caddyfile from `/etc/caddy/conf.d/`, and
  `deploy/glasscoins-tg-relay.service`). The bot's token is in
  `/etc/glasscoins/tg-bot-token`, readable by root alone, handed to the
  service by systemd. The deploy workflow does not install either yet.

## Status

Tested locally only, against a fake Telegram. Not yet run against real
Telegram: that needs a bot from BotFather, the Mini App on an HTTPS host, and
the relay bot running (`crates/tg-relay/README.md`). Open points: the copy in
CloudStorage is polled every few seconds, so a device taking the wallet over
waits on that; Telegram Desktop and Web have no SecureStorage, so the words
sit in DeviceStorage there (the app says so); the Mini App's code is served
fresh on every open.
