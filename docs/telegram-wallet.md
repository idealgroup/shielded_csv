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
  go straight to the node's HTTPS services; nothing is proxied. Unlike the
  Delta Chat app it keeps the node's courier, so it pays and is paid by the
  browser wallet, and has contacts outside Telegram
  ([wallet contacts](wallet-contacts.md)).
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
| The 12 words | SecureStorage, `glass_words` | iOS Keychain, Android Keystore. Where a client has no SecureStorage (Desktop, Web), DeviceStorage. |
| The wallet and the app's state | localStorage while open, mirrored to DeviceStorage `glass_local` | Encrypted (AES-GCM) under a key derived from the words. The mirror is rewritten after every change and read back before the app starts. |
| The wallet's copy for other devices and recovery | CloudStorage | The chat wallet's sync entries (claims and snapshots, `web/client/src/wallet-sync.js`), sealed under the words, split into 4096-character values, named with their kind in `sync_index`. The last few claims and snapshots are kept, and the last few `gone` markers of deleted wallets. |
| Messages between wallets | The bot's mailbox | Sealed between the two apps; removed once handled. |

CloudStorage is Telegram's per-user, per-bot store on its servers, so the copy
reaches every device of the account. A new device opens the wallet with the 12
words, as the chat wallet's second device does; one device works at a time,
and opening the app on another claims it (the chat wallet's rules).

**One wallet per account.** The account's bot mailbox and cloud copy belong
to one wallet at a time: the one whose claim was written last. The first
screen offers Create only while the cloud holds no wallet, but a device can
still hold another one: the wallet was deleted on another device while this
one was closed, or it was made before that rule. Such a device steps aside
(`displaced` sync mode, `displacedBy` in `wallet-sync.js`) as soon as it
reads the cloud: no cycle, no copies, and no reading of the mailbox, whose
messages are sealed to the account's wallet and would be lost to one that
cannot open them. Its wallet stays on screen with a banner:

- **"This wallet was deleted on another device"**: its own `gone` marker is
  in the cloud, with no claim of its own made after it. Remove from this
  device clears it here only; its contacts were told when it was deleted.
- **"Your Telegram account uses another wallet now"**: the last claim in the
  cloud is another wallet's (which the device can tell, since it cannot open
  it). Use here claims the account back, and the other wallet's devices step
  aside in turn; Remove from this device clears it here only and tells its
  contacts. Its coins stay in it until it is removed.

The wallet module tells unopenable entries apart by the kind the host passes
with each (`sync_index`'s `k`).

## Flows

**Setting up.** Bot → Start → Open wallet → Create. The words go to
SecureStorage, the wallet to DeviceStorage, the first copy to CloudStorage.

**Add contact** opens Invite with a link, with two: Someone on Telegram (the
bot's invite, "Inviting people" below: they start the bot, so it notifies
them) and Someone not on Telegram (a contact link through the courier,
"Contacts outside Telegram" below). The app no longer offers Telegram's
contact picker; the pairing below is what both a pick and an invite run, and
the bot still takes picks.

**Adding a contact.** In the app, Choose from Telegram asks the bot for Telegram's
contact picker and closes; the bot's chat shows a Choose contact button
(`KeyboardButtonRequestUsers`). The picked person's Telegram id reaches the
bot, which puts it in the chooser's mailbox. The two apps then pair through
the bot without showing it a wallet key:

1. The chooser's app makes a one-time P-256 key before it closes for the
   picker and gives the bot its public half with the pick (`POST /pick
   {eph}`); the bot sends `hello` with it the moment someone is picked, so
   the chooser need not open the wallet again, and puts `{ picked: { id,
   name, eph } }` in the chooser's mailbox, by which the app keeps the
   private half for that pairing. (Without the key, after a bot restart,
   the app sends the hello when next opened.)
2. The other app answers `hello_card`: its own one-time key and its card
   (wallet messaging key and a standing request), sealed under the ECDH
   secret of the two one-time keys.
3. The chooser's app opens it, keeps the contact, and sends `hello_done`: its
   own card sealed the same way. That takes the chooser's wallet, so it
   happens whenever that is next open (a Mini App does not run in the
   background); the chooser is told only "Rhubarb accepted: you are
   contacts", with nothing to do for it.

Names come from Telegram (the bot sets `name` from the sender's account). A
person who never started the bot cannot be messaged by it (Telegram's rule).
The picker also gives the bot the picked person's username (kept in memory,
by id), and when the hello cannot be announced to them the chooser gets
"Dan has not opened the wallet bot yet…" with an **Invite Dan** button: it
opens the chooser's chat with Dan with an invite already typed in
(`t.me/<username>?text=`, the chooser's own invite link, as Invite to the
wallet makes), so one tap on Send sends it. With no username (or after the
bot restarted) the button opens the share sheet with the same text. Once Dan
starts the bot with it and creates a wallet, the two pair as through an
invite. The bot is trusted not to swap the
one-time keys (an honest-but-curious relay, as the Delta Chat bridge is).

**Inviting people.** Add contact → Someone on Telegram asks the bot for an open
invite link, `t.me/<bot>?start=<code>`, and opens Telegram's share sheet with
it; it can go to any chat, a group too. The code names the inviter and an
expiry a week out, signed under a key derived from the bot's token
(`make_invite` in the crate), and fits Telegram's 64-character `start`
parameter. Whoever starts the bot with it, including someone who never used
the bot, is told who invited them and gets the inviter in their mailbox as
`{ picked }`; once they create their wallet, the two pair as through the
picker. Anyone holding the link can use it until it expires (an open
invite): a forwarded link adds whoever taps it. An expired or forged code
gets "This invite has expired".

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

**Paying any wallet.** Send's field takes any payment request, pasted or
scanned with Telegram's scanner, a browser wallet's too; Request's Share puts
this wallet's request into a chat, and a browser wallet pays it. The requests
name the courier as well as the Telegram address, so the proof of a payment
from a browser wallet goes there, and the app collects it
([wallet contacts](wallet-contacts.md#paying-across-wallets)).

**Contacts outside Telegram.** Add contact → Someone not on Telegram makes a link
to the browser wallet's page, good for a week, into Telegram's share sheet;
that page offers to open it in this Mini App instead (a `startapp` link), and
Send's field takes a pasted one. Such contacts
talk through the courier, never the bot, and get no notifications
([wallet contacts](wallet-contacts.md)).

**Deleting the wallet.** Backup (hold) → Delete wallet → Hold to delete. The
app stops its cycle and its copies, and sends each contact a sealed `gone`
(under the wallet's messaging key, so only the deleted wallet could have sent
it). Then the host removes everything the
account's wallet left with Telegram and the bot: the copies in CloudStorage
(listed by key, and by the index for a client that cannot list), the mirror
and the words in DeviceStorage and SecureStorage, and the messages waiting in
the bot's mailbox. In the copies' place it leaves a `gone` marker
(`{ t: "gone", dev, at }`, sealed under the words like the copies); markers
alone hold no wallet, so the account starts again at Create. Then the keyfile,
its copy for other tabs and the app's own storage go, and the page reloads at
Create. The coins go with it for good: the words alone do not hold a balance.
A device where the wallet was opened keeps its own copy until it is removed
there; the marker tells it, the next time it opens, to step aside and offer
that (see One wallet per account). The same words restored later claim past
the marker. The first screen makes no
wallet in the background in this build: one is made, saved and copied only
when Create is tapped.

What a contact sees: the bot tells them "Alice deleted their wallet.
Payments to them stop until they add you again." Their app keeps Alice as a
contact by name, marked Deleted their wallet, with no key and no standing
request left, so she can no longer be paid or asked; her announced payments
and the requests she had sent are dropped, as they would pay a wallet no one
holds. A contact the bot cannot reach is passed over, and its app keeps the
old key until the two pair again.

**A contact with a new wallet.** When a contact pairs again under another key
(after deleting, or from another wallet on the account), their entry takes
the new key and the new wallet's standing request, never the old one's;
requests signed by the old key leave the inbox; and the app says "Alice has a
new wallet", with New wallet under her name for a week. Either side can pair
again, through the picker or an invite. Payment history with the contact is
kept as it was.

**Renaming and removing a contact.** Contacts → Edit contacts → Rename or
Remove, as for courier contacts
([wallet contacts](wallet-contacts.md#renaming-and-removing-a-contact)). A
removed Telegram contact who picks this account again pairs again. Picking
someone already a contact pairs again too, so a wallet of theirs this one
never heard was replaced is picked up.

**A new device.** Open wallet on it, enter the 12 words: the newest copy comes
from CloudStorage.

## The relay bot's interface

Every call carries the Mini App's `initData` in `X-Telegram-Init-Data`; the
bot checks its signature (HMAC-SHA256 under `HMAC-SHA256("WebAppData",
token)`) and takes the caller from its `user`. Addresses are `tg:<user id>`.

| Call | Does |
|---|---|
| `POST /relay {to, payload}` | Adds `{id, from, name, payload}` to `to`'s mailbox and notifies them (`notice` in the crate, by the payload's `kind`: `pending`, `proof`, `request`, `ask`, `hello`, `hello_card`, `gone`; the same text to the same person at most every 30 seconds; none for the last step of pairing). `payload` is at most 16 KiB. |
| `GET /inbox` | The caller's mailbox, oldest first. |
| `POST /ack {ids}` | Removes handled messages from the caller's mailbox. |
| `POST /pick {eph?}` | Sends the caller the contact picker in the bot's chat; `eph`, the wallet's one-time key, for the hello the pick sends. |
| `POST /invite` | `{link, expires}`: an open invite from the caller, good for a week. |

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
  adds whom, and who deleted their wallet (no amounts), and sees which accounts open the Mini App. It
  holds the CloudStorage copy, sealed, and the words in SecureStorage are on
  the device only.
- **The relay bot** sees which Telegram accounts send what size of message to
  which, and when, and who picked whom as a contact. Not wallet keys, requests,
  amounts or addresses.
- **The node** sees the network addresses its calls come from; its courier,
  what [wallet contacts](wallet-contacts.md#who-sees-what) says.
- The Mini App is loaded from its host on every open: whoever controls that
  host or its domain can change the code. For more than test funds, releases
  would need to be verifiable.

## Trying it

- `npm run build:telegram -- --relay <relay URL> --bot <t.me link>` in `web/`
  builds `dist-telegram/` (`--courier <url>` for another courier than the
  network file's; `wallet` in the network file is the browser wallet's page,
  which contact links open); `--dev` adds a fake of Telegram's script
  (`web/telegram/dev/`) so the page runs in a plain browser with one fake
  account (the relay bot refuses its unsigned initData).
- `web/test/telegram.test.mjs` (part of `npm test`) runs two Mini Apps, the
  real relay bot pointed at a fake Bot API, and the local node: pairing
  through the picker without a wallet key reaching the bot, a payment, a new
  device from the cloud copy, a page whose storage the client cleared, and a
  deletion: what is left behind, what the contact sees, and pairing again
  with the new wallet. Beside them a browser wallet (the same module, built
  as the browser has it): the two pay each other's requests, add each other
  by a contact link, and pay and ask through the courier.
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
- The courier the Mini App's requests name, and the browser wallet its
  contact links open: the chat-demo server's own site,
  `https://2.29.129.43/courier` and `https://2.29.129.43/` (the same node),
  so a request is named by one courier URL whichever wallet made it.

## Status

Tested locally only, against a fake Telegram. Not yet run against real
Telegram: that needs a bot from BotFather, the Mini App on an HTTPS host, and
the relay bot running (`crates/tg-relay/README.md`). Open points: the copy in
CloudStorage is polled every few seconds, so a device taking the wallet over
waits on that; Telegram Desktop and Web have no SecureStorage, so the words
sit in DeviceStorage there; the Mini App's code is served
fresh on every open. With two wallets on one account, messages relayed to the
one that stepped aside reach the account's wallet, which cannot open them and
drops them. A device holding a wallet that is open while another device
deletes it can write a copy back before it reads the marker; the cloud then
looks as if it holds a wallet (the first screen asks for the 12 words) until
those copies are pruned.
