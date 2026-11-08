# Wallet contacts through the courier

Contacts between any two wallets that have a courier: the browser wallet and
the Telegram wallet alike, with neither the chat bridge nor the Telegram
relay bot. One code path serves both builds: `web/client/src/client-wallet.js`
("Contacts through the courier") drives `web/client/src/courier-inbox.js`
(the formats, no wallet), and the screens are the shared ones in
`web/client/src/chat-main.jsx` (the Contacts menu with one Add contact, which in
the browser makes the contact link and in Telegram offers it beside
Telegram's own ways, Pay and Ask). Telegram only adds its own
share sheet and QR scanner, through its host (`web/telegram/host.js`).

The same caveats as the rest of this repository apply: proofs are stubs,
coins come from demo issuance, and this is unaudited software for test funds
only.

## Paying across wallets

A payment request is the same format everywhere
([protocol formats](protocol.md#payment-requests)). The Telegram build keeps
the node's courier (`web/build-xdc.mjs`), so its requests name it beside the
Telegram address: a browser wallet paying one delivers the proof to that
courier, and the Mini App collects it in its background cycle, as the
browser wallet does. A Telegram wallet paying a request that names a chat
address relays the proof to it (the relay is what notifies) and delivers it
to the request's courier too, if it names one: a payee who has not added the
payer cannot tell whose a relayed proof is and drops it, and takes the
courier's. A coin is credited once.

Telegram's Send has a request field (Paste, and Scan with Telegram's own
scanner) beside its contacts; its Request shares the request into a chat.

## The inbox

Each wallet has one inbox at its courier, made the first time a card needs
it and kept in the page's storage (`glass_inbox`: `{ courier, secret }`),
copied with the rest of the wallet's state to another device.

- **Mailbox.** One an hour: `SHA-256("glass inbox " ‖ secret ‖ ":" ‖ hour)`,
  the hour being Unix time in whole hours. Only the wallet's contacts have
  the secret, from its card. The courier cannot tell one hour's mailbox of a
  wallet from the next, and a busy hour takes at most the courier's 64
  entries; entries expire with the courier's lifetime, a week.
- **Message.** `{ "v": 1, "box": … }` as JSON, the box sealed between the two
  wallets' messaging keys exactly as the relay seals (AES-GCM under HKDF of
  the secp256k1 shared secret, `relayKey` in `client-wallet.js`), its kind
  inside as `k`. Nothing outside names the sender, the recipient or the kind:
  the reader tries the box under each courier contact's key, and the one it
  opens under sent it. A box no contact's key opens is dropped.
- **Kinds.** Those the relay carries: `card` (name, messaging key, inbox and a
  spare request), `request`, `ask`, `gone`. Proofs and heads-ups go by the
  courier the paid request names, as for any payment.
- **Reading.** While the app is open, every background cycle reads this
  hour's mailbox and the last one (a sender's clock a little behind). After
  an absence it catches up from the first hour not read through, a day at a
  time, back a week at most. Entries handled are noted per mailbox
  (`glass_inbox_seen`), and staged and handled as relayed pushes are, so a
  crash between reading and handling replays.

## Contact links

`<wallet page>#contact=<secret>.<key>.<name>&via=<courier>[&tg=<bot>]`: a
fresh 32-byte secret and the inviter's messaging key (base64url), the name
the inviter's card gives and the inviter's courier (URI-encoded), and, for a
link made in the Telegram wallet, its bot. The fragment never reaches a
server. Such a link opens the browser wallet's page (`network.wallet`),
which offers "I use the Telegram wallet": that opens the same link in the
bot's Mini App, `https://t.me/<bot>?startapp=c<secret><key><name>` (all
base64url, under Telegram's 512 characters; the courier is left out, the
Telegram wallet's own being the one named), where the app takes it from its
start parameter once per launch. This needs the bot's Main Mini App set in
BotFather. Otherwise a link is pasted or scanned into Send's field, in either
wallet.

1. Whoever opens it becomes the inviter's contact at once, by the key and
   name in the link, shown as "Waiting for their wallet". Their wallet posts
   its card, sealed to the inviter's key, inside `{ v: 1, from_key, box }`
   sealed again under `SHA-256("glass contact link key " ‖ secret)`, into the
   link's mailbox `SHA-256("glass contact link " ‖ secret)` at the
   inviter's courier.
2. The inviter's wallet reads the mailboxes of its links while they live (a
   week, `glass_contact_links`), keeps each newcomer as a contact and answers
   with its own card into their inbox. A link is open: everyone who opens it
   in that week is added, so it can go into a group.
3. The newcomer's wallet opens the answer under the key from the link: the
   pairing is done, and either can pay or ask the other.

A courier contact is `c:<messaging key>` in the contact list (`route:
"courier"`). The name in a card is the one the wallet gives itself: the
Telegram account's name, or the name typed in the browser wallet when making
or opening a link.

**Someone with no wallet yet.** The same link does it: the browser
wallet's first screen says who invited them, Create makes the wallet, and the
next screen adds the inviter (with the name the newcomer gives themselves).
The link waits in the tab's storage meanwhile, off the address bar.

## Renaming and removing a contact

Contacts → Edit contacts gives each contact Rename and Remove. A name given
here stays: the contact's later cards, and Telegram's name for them, no
longer change it (`named` on the entry).

Remove asks first. Here only: the
contact is not told. What waits from them goes too (their requests in the
inbox, payments they announced, an ask still open for them, a pairing under
way); past payments keep their name. Whatever they send afterwards opens
under no key this wallet holds and is dropped, though a courier contact
still knows the inbox secret and can take up room in it. They can be added
again by a new link (or, in Telegram, a new pairing, which they can also
start).

## Paying a contact

As for the chat wallets: by the spare request their card left, at once, or
else by asking (an `ask`, answered by a `request` when their wallet runs).
Requests to and from contacts are signed by the messaging key, so a wallet
takes them only under the key it knows; the browser wallet's own requests,
shown to anyone, stay unsigned, since a key on them would link them all.
When a payment lands on the spare a courier contact held, the payee's wallet
sends them a new card (`refillSpares`), so the next payment needs no ask.

## Who sees what

- **The courier** sees mailbox names it cannot link to one another or to a
  wallet, how many messages arrive per mailbox, their sizes and times, and
  the network address of whoever posts or reads. Not who talks to whom, keys,
  amounts, kinds or Telegram identities.
- **Anyone holding a link** for its week can add themselves, and see the
  inviter's name and messaging key; whoever has seen the link's mailbox can
  read the newcomers' keys there too.
- **A contact** holds the inbox secret: they can see how many messages the
  inbox gets each hour, and can fill an hour's 64 entries with messages that
  do not open (dropped, but they take the room).
- **The Telegram relay bot and Telegram** see nothing of courier contacts.

## Limits

- No notification for courier contacts: a message is seen when the wallet
  is open (the relay bot, which notifies, never sees them).
- The inbox is one per wallet, not one per contact: one read per hour for the
  wallet, at the cost of the courier seeing the inbox's volume.
- A gone (deleted) Telegram wallet tells its courier contacts too; the
  browser wallet has no delete yet.
