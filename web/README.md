# Glass Coins web app

Browser wallet over `crates/wallet-wasm`, and a block explorer, served by a small Node.js static file server (`server.js`; any server that serves `dist/` the same way would do). Coin proofs, gift proofs, payment links and requests to contacts travel through the node's courier; nothing in the app keeps state on a server of its own, apart from the anonymous [onboarding metrics](#metrics) and the day's count of wallets made for the [captcha](#captcha), when they are turned on.

The UI is React with [interior.dev](https://www.interior.dev/) components, set in Glass Sans (`client/fonts`: Quicksand, SIL OFL 1.1, cut into the four weights the app uses with a ₿ drawn from its own B, and renamed as the OFL requires of a modified copy), copied as source into `client/src/components/interior` (MIT, see the `LICENSE` there), styled with Tailwind in black and white only: white on black in dark mode, black on white in light mode, no greys or accent colour (errors stay red, and history amounts are green when received and red when sent, as in the wallet before). Every control is an interior component: buttons, links, list rows and the QR are PressDepths (one without depth reads as text), the backup is HoldToConfirm, sending is Slide to Confirm (added to the interior fork, lucidLuckylee/interior; on the keyboard, Enter or Space held until the knob reaches the end), and menus and fields are their Popover and FloatingLabelInput. `client/src/main.jsx` is the app; `client/src/client-wallet.js` drives the wasm wallet. It is one screen with no overlays, sized for the visible area of a small phone (an iPhone mini or SE with the browser's bars), upright: a phone on its side shows "Turn your phone upright" instead (a page cannot lock the orientation outside fullscreen; the manifest asks for portrait where the wallet is installed): the page itself never scrolls, and a long history scrolls in its own area. A segmented control at the bottom, where the thumb is and with nothing under it, switches between Activity (balance and history, with Hold for backup and Explorer just above the bar), Request (two modes, switched by an icon button and remembered: the QR, for whoever is in front of you, on a card that holds the amount and message it asks, with Share on a phone or tablet (Copy on a desktop) under it; and the contacts, for someone elsewhere, as a list to ask from; a tap on the card or on a contact opens the message and Send's number pad; a gear beside the switch opens the courier and Import as pages of the same view; see Request below) and Send (the payment request field, with a Paste button inside it while empty and contacts, scan and gift beside it, above the bar; the number pad and slide to send below it, and between them, in two lines, what the request is: the address it pays (its start and end), then its courier and the payee's message; scanning and gifting show what to do as numbered steps above the bar and Back below; the gift button turns the pad into one that makes a gift link). Each sent transfer's history row has a small share button for its coin proof: it opens the system share sheet with the proof file, or saves the file where files cannot be shared. Until the transfer's sigil is on-chain there is no proof, so the button is greyed and a tap or hover opens a popover saying so. While a sent payment's sigil is not on-chain the wallet cannot sign another; a send then offers Queue, which keeps the payment in this browser (`glass_queued` in `localStorage`, not in the keyfile) as a Queued row in Activity. Its button opens a menu: Send opens Send with the request and amount filled in, to confirm with the slide again (a successful send removes the row), and Remove drops it. While a sent payment is still pending, Send is greyed with a line saying to send once the last payment is on-chain. A payment to this wallet shows in Activity as Announced (Announced from Alice when the address it pays is named, as below), on the payer's word alone, as soon as the payer's publisher has accepted it (the payer's announcement in the courier with the publisher's receipt, `incoming()`; the payer's wallet posts it once the sent payment shows as Pending, and again from the background cycle if that failed, so it never holds up the send), not in the balance until its proof arrives and it becomes Received. A payment request is read with the static `GlassWallet.parse_request(network, request)`, outside the wallet queue, so a pasted request is ready at once even while the background cycle waits on the network. Import, in Request's settings, credits the coin a payer's proof file carries. Recursive proofs are stubs, so where the payee's courier has the proof the shared file is a 200 KB placeholder saying so; importing it changes nothing, as that coin arrives through the courier. A payment to a bare address has no courier: its row says to share the proof with the payee, the button shares the real proof (fetched ahead, since sharing must start within the tap), and the payment counts as delivered once it is shared or saved. The background cycle never downloads a proof by itself. Every tab's top section has the same height, so the bar never moves, and the whole wallet is a fixed-height block centred on taller screens. One width rules every tab on every screen: the block is at most 364 px wide, including on a wider phone or desktop, and narrower when the screen or the height available to Request's card (below) requires it. Activity, Request and Send share that cap, so the tab bar, the lists, the pads and the QR stay aligned and narrow together on a short screen rather than the page scrolling (`WalletFrame` in `client/src/shell.jsx`). The 12 backup words are entered and shown in a numbered grid in a modal (`client/src/mnemonic-input.jsx`): paste fills it, words complete from the BIP39 list (`client/src/bip39-english.js`, taken from the `bip39` crate), and unknown words are marked. The words alone restore the wallet, from its encrypted backup at the courier (see Backup).

## Motion

Everything that changes on screen animates, with [Motion](https://motion.dev) as the interior components do, and only through opacity and transforms (a banner's or an annex's height as it opens and closes, and the row of links above the tab bar, which gives its room to Send, are the exceptions). `client/src/motion.jsx` holds the shared timing: the interior components' spring for things that move, and short fades (180 ms in, 120 ms out) for things that change in place. A change of view is a swipe (`Slide`): switching tabs, the top section, the pane and the links above the bar slide in from the new tab's side while the old ones slide out the other way and take no taps, and the tab bar stays put; Request's list, pad and settings pages, and Send's pad, scanner and gift link, swap the same way; Request's card and its field, in the top section, cross-fade. The login and the wallet cross-fade, as do the empty Activity and its history and labels that change in place (Copy, Share, Import, a history row's status). A QR drawn before shows at once; any other (a new visit, amount, message, courier or size) shows its placeholder, white with the shield, in the same frame, never the QR it replaces, while a worker draws it on an OffscreenCanvas (`client/src/qr-worker.js`, over `qr-draw.js`; the page itself draws it only where there is no OffscreenCanvas), and then it comes in from each corner towards the middle, module by module, so drawing a QR never holds up anything on the page. History rows fade in and out while the rest glide into place, banners open and close, and the typed amount pops each digit in. Reduced motion (`MotionConfig reducedMotion="user"`) keeps the fades and drops the movement.

## Requests, several payees, backup

**Request.** Request has two modes, switched by the icon button at the right of its top section (the person in QR mode, the QR in contacts mode) and remembered in this browser (`glass_request_mode`); a new wallet starts in QR mode. Beside the switch a gear opens the settings (below). In QR mode one card runs from the buttons' top down the page, as wide as the tab bar: it is a button like the two beside it (the same border, corners, depth, highlight, press and focus ring, and the same colours: white with a black border and slab, black with white ones in the dark, where the code keeps its white square), except that its outline is a single path with a notch at the top right, where the two buttons sit in the place they have beside the field in contacts mode, the card's padding left of and under them (the buttons are the size of Send's, so they and a field's box start and end on the same lines); at its top left a tag says what the code asks, in a box of the opposite colour (black, white in the dark, as the tab bar's selected segment) as tall as the buttons that keeps the card's padding from the border, the notch and the code and starts on the code's left edge: the amount and then the message as one run of text that wraps under the amount (₿ 0 and "Any amount" by default), the box growing down; and the code fills the card's width below (the card is as tall as the code needs, and a long tag takes its lines from the code only where the height is short). Share, or Copy on a desktop, is alone under the card. In contacts mode the top section is a field, Request from, that filters the contacts by name or takes a pasted contact link (which opens the contact form with it, as on Send), and the pane lists the contacts in Activity's frame: a tap asks the contact, its pen edits it, and one kept without a request (named in Activity only) is dimmed and can only be edited; Share my contact and Add contact are above the tab bar.

**The pad.** Tapping the card, or a contact, opens one pad: the message the payer sees, in a box of two lines under the top row (60 characters, Paste while empty, × to clear), the amount in Send's place with the currency toggle, the number pad, and one button. From the card it reads Show QR, and takes the amount and message typed (0 asks any amount): a new amount or message asks a new request with the other kept and shows its QR at once (the request issued ahead takes the amount and message, `GlassWallet.with_terms`, static, on its own fresh address, and the next is issued behind it), which replaces the one on show in Activity unless that one was paid or sent to a contact (including an unconfirmed send); edits made while creation is pending replace the last request that finished, so only the latest unpaid edit remains; with neither, the any-amount request shows again. From a contact the pad starts empty and the button reads Ask Alice (Requests to contacts, below). The request on show stays across tabs and reloads (`glass_shown_request`); the any-amount one stays too, until a payment comes in, so a visit to Request does not issue an address (each is one more for every sync to look up). Reopening the pad while creation is pending uses the amount and message currently shown on the card. On short screens, the pad scrolls below the message so it cannot cover the amount or hide the confirmation button. If saving a newly issued request fails, the pad keeps the amount and message, shows the error, and lets the user retry instead of silently showing the old QR. While a new amount or message waits for its request, the card shows the placeholder and Copy and Share hand out nothing rather than the request it replaces. Each such request is on an address of its own, so the payments received on that address answer it: Activity shows each as a Request row among the transfers (Asked Alice when it was sent to a contact), by the time it was asked, with its amount and Open, ₿ N paid, or Paid; tapping one shows its QR on Request for that visit without changing the remembered mode, and its bin takes it off the list (the one on show gives way to the any-amount request), though a payment to it still arrives. They are kept in this browser (`glass_requests`), with what each transfer to them brought, by transfer, since the wallet's history the app reads is its latest twenty transfers: a payment that has left it still counts.

**Request's settings.** The gear swaps the pane as picking a contact does, rather than opening a menu over the code: the top field reads Settings, with × back to what was on show (a pad keeps what was typed), the gear is lit, and the pane lists Courier, with the current courier's host, and Import a proof file, which says how the import went. Rarely needed, they stay off the page until asked for.

**Courier.** Courier, in Request's settings, is a page deeper in the same frame (‹ back to the settings, × out of them): its rows are this network's courier, any courier added in this browser, and No courier, the one the requests name inverted with a check; Add a courier, above the tab bar, takes a new one once it answers. Changing it rewrites the request on show to name the new courier on the same address (`GlassWallet.with_courier`, static), so the QR changes at once. The choice is remembered in this browser (`glass_courier`), and every courier chosen is pulled from (`glass_couriers`), since a payment to a request issued earlier goes to the courier that request named. With no courier, a request names none: its payer shares the proof as a file (the row's share button), and the payee imports it with Import in Request's settings. Gifts and payment links keep using this network's courier, whichever courier is chosen, since the link's reader has only that one.

**Several payees on one sigil.** In Send, once the pad has a request and an amount, a + beside the amount keeps that payment and puts a new one on the pad. ‹ beside it then steps back to the payment before, and while the pad is not on the last payment the + is › to the next, each brought back onto the pad to check or change; the pad's payment must be payable (or still empty) to step away from it, so every payment kept is. The request field then reads "Payment 2 of 3", with × in it to drop the one on show, and the line under the amount gives the total of all of them. The slide pays them all in one `pay` call: one sigil, one finalisation; an empty payment is left out. A payment link is paid on its own. If the send fails, Queue keeps each payee as a queued row.

A publisher's permanent `507 persistence-required` refusal pauses automatic
publication for that wallet's pending nullifier at that pinned publisher. The
pause is shared in browser storage, so another tab or reopening the app does
not start resubmitting. If the browser cannot save that metadata, it pauses
this tab and warns to keep it open. Activity shows **Publication paused** with
the reason.
After the network operator repairs publisher storage, **Retry publication**
submits the existing signed pending transaction; it never creates another
payment. Confirmed deliveries and backups continue. Ledger advancement and
coin receipt still respect the wallet's pending-publication guard until
ratcheting succeeds. A refused gift claim retains its saved recovery state and
stops the current polling loop. Saved gift claims are tried again once when
the app reopens; they do not use the main wallet's persisted publication pause.

**Backup.** The wallet backs itself up after every background cycle in which it changed, and once each time it opens, so the courier keeps the backup (`back_up`): everything but the seed, encrypted under a key the words derive, at the courier in `client/network.json` whichever courier the user names, since that is where the words alone find it ([backup and restore](../docs/wallet.md#backup-and-restore)). Hold for backup shows the 12 words, which restore the wallet from that backup, and offers Save wallet file: the keyfile, through the share sheet where the device has one, else as a download, which restores it without the courier. On the login screen, I already have a wallet takes the words (`GlassWallet.restore`; "No backup found for these words" when the courier holds none) or, with From file, a saved wallet file; either replaces the unused wallet made in the background, the words only once their backup is found, and only while it is unused: once a tab has taken it (Create, a gift link, or a page that opened it), a restore in a tab still on the login screen is refused ("This browser holds a wallet already: reload to open it"). Whether it is unused is kept beside the shared keyfile in IndexedDB (see Storage), so every tab reads it alike. Anyone with the words or the file can spend the wallet. Once a wallet is open the app asks the browser to keep its storage (`navigator.storage.persist()`), which the browser may refuse. The unused wallet made in the background is not backed up until Create takes it. While a backup fails (the courier out of reach, holding the backup of a copy of this wallet that moved on its own way, or refusing one this large), Activity shows Not backed up with the reason, until an upload succeeds.

## Payment requests as links

Copy, Share and the QR on Request give the request as a link to this app (a tap on the QR's card opens the pad; Copy copies), `https://<site>/#pay=<request>` (this page's origin and path), so any browser, or a phone's camera app, opens it; after the `#`, the request never reaches the site's server. It opens Send with the request filled in, after Create (or I already have a wallet) for a visitor without one. The app reads it as it loads and takes it out of the address bar at once, as it does a gift's or payment link's secret and a contact card, keeping it in memory until a wallet is open. Links in the `?pay=<request>` form, which earlier versions handed out, open the same way. Send's field (typed, Paste or scanned) and Add contact read such a link, from any site serving the app, as well as a bare request or a `scsv:` or `web+scsv:` link; over https the app also registers itself for `web+scsv:` links. The CLI takes the request itself or a `scsv:` link, not the https one.

## Gifts and payment links

A payment link meets through the node's courier (`client/src/rendezvous.js`), so the app needs no server of its own for it. A link carries a random secret after the `#`, which never reaches a server: SHA-256 over a tag and the secret names one courier mailbox per direction, and the messages are sealed with AES-GCM under another hash of it, so the courier holds only opaque bytes and only whoever has the link can read or write them. Each side polls its mailbox every 1.5 s; messages wait for the courier's proof lifetime, so neither side has to be online when the other writes.

- **Gift** (`/#gift=<secret>`, Send's gift button): the giver picks an amount on the pad and slides; the wallet makes a throwaway account (a 16-byte secret, shown as 32 hex digits) and pays it as an ordinary payment (`GlassWallet.give`), its proof going to this network's courier, and the link and its QR show at once, the payment published and the background cycle delivering the proof as for any payee. The secret is in the fragment, never the query, so it reaches no server or log. The link says to treat it like cash: the giver keeps the secret and can spend the coin again before it is swept, and anyone who reads the link, in a messenger or over a shoulder, can sweep first; whoever sweeps first gets the coin. Opening the link (`getGiftLink`, read as the page loads and taken out of the address bar at once) derives the gift account and its address from the secret, pulls the proof from the courier and verifies it as any received coin, and sweeps the account into the wallet in this browser (`GlassWallet.sweep_gift`, `claimGift`): with no wallet here, once the landing below is answered with Create, one is made and its 12 words are shown as ever (Hold for backup); with one, that wallet is kept as it is and the gift comes in as one more payment to a fresh address of it. The sweep is an ordinary payment from the gift account, so it needs the publisher and lands as a sigil: the banner follows it (waiting for the gift while the giver's payment is not on the ledger, then moving it), and the coin shows in Activity as Announced and then Received. The gift account's keyfile and secret stay in this browser (`glass_gift_<address>`, `glass_pending_gift_<address>` in `localStorage`) until the sweep's exact coin is verified in the destination wallet's received history, so a reload resumes every pending gift from its saved signed state instead of signing twice (ratcheting an already-landed sweep before any resubmission, even after the original signing anchor expires); each gift removes only its own entries when finished. Delivery to the courier alone does not show Gift received: the app pulls from the default courier and verifies that coin identifier first, restoring the wallet's usual courier afterward. Failed or deferred receipt keeps the saved gift for retry, while a coin already credited by another tab or the background cycle also completes the claim. The older single `glass_pending_gift` entry is still read until that claim finishes. Sweep requests name the network’s default courier even if the wallet’s ordinary requests use another courier or none; a network with no default courier refuses the sweep before starting. The wait for a gift ends after 15 minutes, with a message that it has not arrived. The keyfile is stored unencrypted in the recipient's `localStorage` until the sweep coin is credited, so anyone with access to that browser profile can take the gift meanwhile. Tabs sweep one at a time per gift (a Web Lock on the gift's address). Distinct devices can race before either sweep lands: a queued publisher conflict stays pending, but once validator-attested inclusion proves another copy's sigil won, the losing claim reports already received and clears its dead recovery state. This also applies if the losing copy saved its outgoing payment but never reached signing; a failed lifetime proof alone cannot clear it. A link opened again after its gift was swept, in a second tab or within the courier's 7 days, says "This gift was already received" (the app asks the gift's status first, `giftStatus`, and does not sweep a claimed gift unless this browser's own sweep of it is still being delivered or credited) and removes the pending secret and keyfile. The landing asks the same before it shows its choices: with the coin at the courier its headline names the amount ("You've been sent ₿ 3", as the proof states it, unverified until the sweep), a claimed gift reads "This gift was already redeemed" with an Open the app button and no choices, and one whose coin is not there yet reads "This gift isn't ready yet, try again in a minute" with Retry. The courier keeps a gift's proof for 7 days: a gift not swept by then cannot be, and only the giver or whoever holds the link can take it back before. So the giver's browser keeps each gift it made (`glass_given_gift:<id>` in `localStorage`, secret, amount and time, written before the payment) as a Gift link row in Activity. The saved entry is retained even if sending fails, since the payment may already be signed or submitted and a recovery read can fail too; an unfunded attempt can be removed explicitly. Its button copies the link again or removes the row, and its state follows the gift (`giftStatus`, asked for each unclaimed gift from the refresh at most every 20 s, kept in the entry and only ever moving forward): Gift on its way until the coin is at the courier, Gift link while it can be taken, and Gift received once it is swept, when the row stops offering the link and keeps only Remove; rows older than 7 days drop away. Each gift uses a separate record with a random id, and status replies write independent markers, so stale Activity state in another tab cannot overwrite a gift's secret or regress its status. The older `glass_gifts` array remains readable without being rewritten; its records use stable, domain-separated SHA-256 ids derived from the gift secret, so an old tab reordering that array cannot transfer a removal/status marker to another gift. Earlier index-based markers are ignored because they cannot be safely attributed; a previously hidden old row may reappear. New stable removal markers survive reorder and reload. A `#gift=` link pasted into a tab that is already open reloads the page to open it, and one pasted into Send's field (a bare `#gift=<secret>` or a link from any site serving the app, scanned as well) is swept into that wallet the same way, with the banner in Activity. A browser with no wallet does not make one for the link: the gift landing ("You've been sent a gift") asks first, with I have a wallet on this phone (Copy link, and to open the wallet and paste the link into Send) and Create a new wallet here, which makes the wallet and sweeps as above. Messengers often open links in their own in-app browser with storage apart from the phone browser's, where a new wallet is easily lost with the gift, so when the user agent looks like one (`inAppBrowser`: Facebook, Instagram, Line, Twitter, TikTok, Snapchat, Telegram, Android's `wv` webview, iOS `Mobile/` without `Safari/`; best effort, it can be wrong either way) the landing warns above the choices and, offers Open in browser on every platform: on Android an `intent://` link carrying the fragment; elsewhere (iOS) the `x-safari-https://` scheme, which iOS 17+ opens Safari with from many webviews, then, if the page is still showing 800 ms later, the share sheet (`navigator.share`), which has Open in Safari, and failing that (no share sheet, or it is dismissed) the link is copied with a line saying to paste it in the browser. The iOS warning says to tap Open in browser and choose Safari in the sheet. Create stays available.
- **Payment link** (`?pay-link#…`): see above.

## Explorer

`/explorer` (`client/explorer.html`, `client/src/explorer.jsx`, linked from Activity and from a sent payment's row) shows what the node's [explorer service](../API.md#explorer) serves, in the wallet's style: its top reads "N Blocks", the Shielded CSV blocks (blocks whose transactions carried sigils), with the DA blocks scanned under it. Landed lists the Shielded CSV blocks alone, newest first, numbered among themselves, each with its DA block height beside it (a DA block whose bundles were accepted under two ledger roots, as after a reorganisation, is listed once per root, so the list pages by number). A transaction shows its whole id, linking to the DA chain's explorer (a small arrow after it marks the link), and Wallet key match when a nullifier matches this browser's wallet history (other sigils' keys are not listed), and tapping a block opens its transactions' publications (closing the one open before), as the node reads them from the DA chain, laid out as tappable parts, the length in bytes of the annex or leaf script after them. An annex shows its prefix and data tag; a commit-reveal reveal shows its witness: the signature, the leaf script's key, `OP_CHECKSIG`, `OP_FALSE`, `OP_IF`, the `glass` tag and one token per data push (the commit, which carries no data, is not shown), `OP_ENDIF` and the control block, with the bundle's parts in a second row. The bundle's parts are the same for both: the publisher key and its bundle signature, then per anchor group the anchor and its one-byte count, each nonmatching sigil shown by its first bytes, and a sigil matching a local wallet key split field by field (nullifier, state commitment, signature), in the same style as every other part; tapping a part opens a popover saying what it is, with Copy for its bytes; a value shortened with dots shows whole in a hint, tapping it copies it, and copying a selection that takes in any of it copies it whole; Pending, the bundle in the mempool and the sigils the publisher accepted, each with a receipt, that no bundle holds yet (preconfirmed); and Yours, which lists this browser's wallet keys and the locations the node reports for them, opening into the server's claimed anchor, state commitment and signature's two halves (the nonce point R and s). Only public data is shown: a sigil is a nullifier, a hiding commitment, an anchor and a signature, with no amount, address, payer or payee. Which sigils are yours comes from this browser alone: the wallet keeps its sent payments' nullifiers with its cached history (`glass_app_cache`), and the explorer page reads them there and finds them in the bundles, mempool and blocks it loads like any viewer. Only one in none of those is looked up in the publication index (`/publication/{nullifier}`), once per page load, and that lookup does tell the explorer service the nullifier (the node learns it anyway when the wallet ratchets).

The browser does not verify explorer publications. `/block/{ordinal}` and
`/bundle/{txid}` data are both shown as unverified claims, including when a
server reports `verification: "verified"`. Both transaction details and Yours
label matched commitments and signatures as claims. A matching cached wallet
nullifier identifies only the local key; it authenticates no commitment, anchor,
signature, validator identity, or ledger acceptance in the response.

Under validator sequencing (`"sequencing": "validator"` in `network.json`, which the explorer reads from the service's `/status`) the blocks are the ledger's own, which exist before any DA block carries them, so the first tab reads Blocks and lists them by ordinal, each Sequenced (the validator signed it; no batch carries it yet), Posted (its batch is in the mempool, its transaction listed) or L1-confirmed (n) (its batch landed, n the DA blocks since, with the DA block beside it); a block's row counts its sigils from the block itself. Opening a posted or landed block lays out the batch that carries it the way a bundle is laid out: its framing (the annex prefix and data tag, or the reveal's witness), the batch tag and block count, then each block's ordinal, publisher key, sigil count, sigils (another account's by its first bytes, matching wallet keys split into nullifier, claimed state commitment, anchor and signature), ledger root and the validator's signature over it; a sequenced block opens as the block alone (`/block/{ordinal}`), with its length inside a batch. Pending then holds only the sigils accepted and not yet sequenced, and Yours says which block each of this wallet's sigils is in and where that block stands. Until a batch lands the validator is the only source of its blocks: Sequenced and Posted are its word.

Explorer polling preserves the oldest opened ordinal when new blocks arrive,
including after the reader has reached the end of history. Scan-only validator
nodes list canonical L2 ordinals independently of DA carrier replay order and
apply the same per-page body budget.

Explorer polling makes at most two `/blocks` requests each cycle: the latest
page and a rotating historical page. A large tip gap is fetched over multiple
cycles while the previous contiguous range remains visible with Loading newer
blocks; head polling resumes once the gap connects. A missing connecting range
shows a retry error. Successful block, status, and pending reads are applied
independently even when another read fails; that failure remains visible.
Older opened rows refresh over successive cycles, so their
posting state and confirmation counts can lag. The final history page is trimmed
at the oldest opened boundary. Load more waits for an active poll and disappears
at block 1. Publication lookup answers are cached as raw locations, and their
labels follow the latest known sequencing mode. While `/status` is unavailable,
only the DA height is shown. An explicit L1 mode retains the lookup's block
number; validator-mode DA landing counters are never presented as L2 ordinals,
regardless of whether status or the lookup finishes first.


## Get coins

If `client/network.json` names a `faucet` (the `glass faucet` service, see [the faucet](../docs/wallet.md#faucet)), a new wallet starts at ₿ 0, is paid ₿ 5 by the faucet as it is made where there is also a [captcha](#captcha) (the welcome), and Activity has Get coins between Hold for backup and Explorer (`client/src/faucet.jsx`). Support is discovered in the background and rechecked on reconnect or return to the page. The button stays hidden until supported welcome submission or configured login providers are known. The prerendered shell does not show an unverified action. On a welcomes-only faucet, clicking Get coins directly submits the saved request and solves the challenge under the hood, with progress and result in the Activity notice banner. With configured providers it opens a chooser retaining GitHub, Google and X sign-in, plus a welcome action if that endpoint is supported. There is no manual status-check control. Sign-in claims work without a captcha endpoint, and a failed welcome capability check does not hide them. A transient provider-status failure retains previously discovered providers. Welcome availability does not depend on faucet balance or queue capacity, since an already-paid address may need proof recovery even when the faucet is empty. An accepted welcome request does not promise a new payout or replenish spent coins.

A sign-in is needed once every thirty days, and the claims that follow need none ([claim tokens](../docs/wallet.md#faucet)). Choosing a provider sends the faucet the wallet's token requests for the thirty days from today (`faucet_token_requests`, derived from the seed in the wallet; no address or payment request) and goes to the provider. Back from it (`?faucet=issued&provider=`), the app fetches the token responses (`POST <faucet>/tokens`), has the wallet complete them into tokens, checking each against the day key the faucet published (`faucet_tokens`), keeps them, and redeems today's with the wallet's faucet request (`POST <faucet>/redeem`): to the user, signing in gets coins, as before. On a later day the chooser shows Claim coins, which redeems that day's token with no sign-in; it is a button and never happens by itself on opening the page. A provider signed in with in the last thirty days is not offered again until they are over (signing in again would get the same tokens), other providers are offered for a further claim, and when nothing is left the chooser says to come back tomorrow. A claim the faucet could not pay (empty, busy) keeps its token; one the faucet no longer knows (it started afresh) drops that provider's tokens so the sign-in is offered again. An account that signed in from another wallet in the last thirty days is told so, with the days until it can sign in from this one.

Where the faucet offers it (`private_google` in its status), the chooser also has Google (private): a sign-in the faucet cannot tie to an account. It and the ordinary Google login are one account's to the faucet, so the wallet keeps their tokens as one and offers neither once either has been used in the last thirty days ([how it works and what it rests on](../docs/wallet.md#faucet)). The app takes a nonce from the faucet for the wallet's token requests, keeps the sign-in under way in `sessionStorage` (`glass_private_login`), and sends the browser to Google, which returns a signed token in the URL fragment to `/private/`. That page shows nothing: it moves the fragment into `sessionStorage` (`glass_private_return`) and returns to the app at once (`?faucet=proving`). The app takes both entries out again, shows Proving your sign-in… in the notice banner with the wallet in view, and proves in the background (`client/src/private-prover.js`): it loads `/private/` once more in a hidden frame, posts it the token, and gets back the proof, which it sends the faucet before fetching its tokens and claiming as after any sign-in. The token is held in memory for the proof and is never sent anywhere. Each notice of such a sign-in carries Find out more (`client/src/private-info.jsx`): a dialog that says in plain words what is being proved, what the faucet is sent and what the tokens are for, and, once the proof is made, lists the four values it shows, checks it in the browser (the prover frame again, running the verifier's own check) and offers it as a file, `glass-sign-in-proof.json`, which `npm --prefix ../private-login run verify-proof <file>` checks outside the browser. The dialog warns that the file carries the account's tag, which someone who knows the account's Google number can recompute. The prover ([`private-login/page`](../private-login/page)) is built with Vite into `dist/private/` by `npm --prefix ../private-login ci && npm --prefix ../private-login run build`, after this app's own build, which empties `dist/`; it is about 4.5 MB compressed and loaded only by someone who chooses this sign-in. Its threads need cross-origin isolation, of the frame and of the page that frames it, so `server.js` serves every page with `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp`; the wallet loads nothing from another origin except by `fetch` with CORS, which isolation leaves alone, and anything added that does (an image, a script, a frame from elsewhere) would need to opt in. `/private/` may be framed by the app itself and by no one else. The OAuth client's authorised redirect URIs must include `<app origin>/private/`. A build without the prover still offers the button if the faucet does, and the sign-in then ends on a missing page: build both where the faucet has `[faucet.google_private]`.

The tokens are kept in this browser (`glass_faucet_tokens` in `localStorage`: the wallet's identity, the faucet's issuer name, and for each provider its unspent tokens, the last day they cover and the last day claimed; and `glass_faucet_tokens_asked`, the day the faucet was last asked for a provider's tokens), not in the keyfile or its backup. They are bearer tokens for one claim each. A wallet restored in another browser gets them back without signing in: once a day at most, for each provider it holds no tokens of, the app sends the faucet the wallet's token requests for every published day, which the faucet answers if thirty of them in a row are on record. That request, like the sign-in's, lets the faucet tie the browser's network address to the account's record; redemptions cannot be tied to either except by timing, and the first one follows its sign-in at once.

The faucet pays one request of each wallet, welcome and Get coins alike (`faucetRequest()`): on an address of its own, naming this network's courier (whichever courier is chosen, the wallet always pulls from that one), kept in this browser (`glass_faucet_request`) and made afresh when the one kept is not this wallet's address. That address is in Contacts as Faucet (marked `faucet` in `glass_contacts`; added again on opening the wallet whenever no contact is kept there, in place of an earlier wallet's), so the faucet's payments read Announced from Faucet, then Received from Faucet: as every received payment, by the address it pays, which only the faucet was given (and the wallet server and courier saw). Without a `faucet`, as in the local `network.json`, a new wallet is minted ₿ 5 in the browser instead (`client/src/demo.js`: unbacked demo issuance; past a few a day from one address, only after a [captcha](#captcha) where it is on), and the prerendered new wallet (`build.mjs`) shows whichever starting balance applies, with Get coins when there is a faucet.

## Contacts

Counterparties keep sharing one long-lived address, so the app lets you name it: tapping a history row's label names its payee, or, for a payment received, whoever this wallet's address was given to, and the rows then read "Paid Bob" or "Received from Alice". When a payment goes out, the request it paid is remembered with the payee's address, so a named payee can be paid again from its row (Pay again) or from the Contacts button beside Send's scan and gift: an address book in a modal like the backup words, listing the named contacts with the start and end of their address. A tap on one pays it, its pen edits its name or request (or deletes it), and Add contact takes a name and a payment request typed or pasted, read as Send reads one; a request for another address moves the contact to it, unless another contact has that address; the list and the form cross-fade. A contact with no request to pay (a name given to one of this wallet's own addresses, or a payee whose request was cleared) is edited by a tap instead. Send then says who it is paying. Names and requests stay in this browser (`glass_contacts` in `localStorage`), never in the keyfile. With a faucet, one is Faucet: the address the faucet pays (see [Get coins](#get-coins)).

**Contact links.** Share my contact, in the contacts, gives this wallet's contact card as a link to this app, `https://<site>/#contact=<request>,<name>` (Copy, or Share on a phone, and its QR): the name typed there and a request for any amount on an address of its own, naming the courier requests name (or this network's, with none) and carrying this wallet's contact key (`contact_card()`), so it can be sent through any messenger and forwarded. The card is kept in this browser (`glass_contact_card`) and the wallet pulls that address with all the others it issued, from every courier chosen here. Opening such a link (or one in the `?contact=` form earlier versions handed out) offers to save the contact, its name editable, in Send's contacts, after Create (or I already have a wallet) for a visitor without one; Send's field (typed, pasted or scanned) offers it too, and the contact form's request field takes the link whole, name and all.

**Requests to contacts.** Ask Alice, on the pad a contact's row opens in Request's contacts mode, makes a request for the amount and message typed (none asks any amount) and sends it to that contact, who must have a request of their own: it is posted to the courier that request names, in its address's mailbox, signed by the key on this wallet's contact card. Asking spends nothing, so it is a button, not a slide; before contacting the courier, the wallet saves the request in Activity as Request to Alice with Delivery unconfirmed. A successful response changes it to Asked Alice. A clear first-attempt HTTP refusal removes only that attempt and shows the courier’s reason. Overlapping retries carry an optional attempt counter in the browser history: an older failure cannot remove a newer attempt, and confirmation from any attempt keeps delivery confirmed. Older saved rows start at attempt zero; this changes no request wire format or wallet keyfile. Network failures, timeouts, ambiguous server errors, and refusals after an earlier uncertain attempt retain the row and its latest reason, since an earlier delivery may have succeeded. An error can mean the courier accepted the request but its response was lost, so the row stays, its payments still count, and asking the same contact for the same terms again retries that request, even after a reload. A fixed-amount request is fulfilled once its full amount is paid; an any-amount request is fulfilled by its first payment. Fulfilled attempts leave the unconfirmed count and another ask for the same terms creates a new request, while a partially paid fixed-amount attempt is still retried on its original address. Local validation and storage errors stop before sending. The 50 recent requests are kept alongside at most 50 unconfirmed attempts; reaching that limit requires explicitly removing an unconfirmed row before a new ask, while retries remain available. An unsuccessful attempt never evicts an older request. Editing a contact request from its QR creates a new row and keeps the original, since the contact may still pay it. The contact's wallet finds it in its courier pull (`requests()`) and Activity shows it among the transfers as "Bea requests ₿ 7" with its message: the name is the contact's whose saved card carries the key that signed it (`signer`; the contact form keeps that key with the card), else the start and end of the address it pays; a tap or Pay opens Send with it filled in, the row reads Paid once this wallet has paid it, and its bin dismisses it. The same request sent twice shows once. They are kept in this browser (`glass_requested`, the newest 100), since the wallet lists only the newest 50 this session's pulls found, and so are the last 100 dismissed (`glass_dismissed`), so a later pull does not bring one back. So a contact's link alone does not let anyone ask in that contact's name, but a contact saved from a request without a key (a payment request, or an older card) never names a request: saving the contact's current link does. Anyone with one of this wallet's addresses can still post a request, unsigned or signed by a key of their own, shown by its address, in plaintext on the courier, so check what a request asks before paying it. Spam and unencrypted requests are accepted for now.

## Storage

If saving a request’s payment status fails because browser storage is full or inaccessible, the wallet stays open and Activity shows Request history not saved with Retry saving. Payments observed during the failure stay in memory for that retry, even if they leave the wallet’s latest history page. Once storage works again, saving updates the request status without counting a transfer twice. Before selecting a request to retry, each ask first saves any pending payment observations; if that still fails, it stops before issuing or sending anything. This background recovery does not relax the rule that a contact ask must be saved before sending. Removing a request that cannot be saved leaves its row in place and reports the error with Retry removing.

Wallet-owned UI metadata (queued payments, asked and received requests, dismissals, the contact card and the shown request) is stored under `glass_wallet_metadata:v1:` keys scoped to the pinned network and the wallet’s public identity. The SDK selects that namespace before wallet callbacks run. Initial WASM loading preserves typed Request and Send drafts; early Show QR and Ask actions wait for the active namespace before issuing an address. A real wallet replacement resets those drafts. Share my contact also waits for activation and reads the saved card before issuing a new address. A failed read or activation shows an error and Retry contact card; it never treats unreadable storage as a missing card. If saving a newly issued card fails, retry reuses that address and preserves the typed name. Replacing a wallet selects a different namespace rather than trying to reuse keys after deletion; late operations bound to the old identity cannot update the new wallet. Opening or reloading the same wallet preserves its metadata.

A per-network registry records the active public identity, a generation, and identities awaiting deletion. The registry must exist before the app saves wallet-owned metadata. A replacement records its new identity and pending deletions before removing any old payloads. If that write fails, the previous active identity remains in the durable record: opening the replacement wallet after a reload can still finish the transition and delete all six old values. A returning identity cannot read or write its metadata until its pending cleanup is complete. Unregistered saved namespaces remain untouched.

Activation, cleanup and metadata mutations run under the SDK’s wallet lock using the latest stored wallet. Each mutation validates its captured identity and generation after acquiring the lock, then reads, merges and writes synchronously; another tab cannot replace the wallet between validation and the write. Request actions await that durable write before contacting the courier. Ordinary SDK calls retry a failed metadata activation even when the keyfile has not changed. Each bound metadata read or write checks the shared owner and generation, rejecting callbacks that finish after another tab has completed a replacement. A tab refreshes its forms when the shared generation changes, including when another tab restored the same identity. A tab blocked on cleanup resumes when the shared pending entry is gone. Changing a metadata binding during recovery preserves that wallet’s pending payment observations; replacing the wallet clears them.

List updates read that namespace before applying changes, so an empty screen caused by a read failure never replaces an existing saved list. Queue, Remove and Dismiss update the screen immediately while their writes wait behind wallet traffic. Pending local changes are applied over refreshed saved lists, so another tab’s storage event cannot undo a tap. A failed save rolls back that local change and offers Retry; retry rereads the same wallet’s saved data before merging the change. Successfully removing a pending queued addition, including through Retry saving, prevents its earlier addition retry from restoring the row. Successful reads restore missing outgoing request rows even when reconciliation has no changes to save. Metadata save errors have their own dismissible banners and retries, so a background refresh cannot hide a failed payment’s Queue offer or another unsaved action. Repeated failures of the same action share one retry; dismissals and queued additions are idempotent, so repeated retries do not duplicate them. Once a queued payment is made, its row is hidden and cannot be resent for the current page’s wallet session, even if deleting the saved row fails or a storage event reloads the stale list. Retry saving only retries deletion. This suppression is in memory: reloading or opening another tab before deletion succeeds can still show the saved row. A dismissed background error stays hidden until storage succeeds, after which a new failure is reported. Received-request refreshes and request-payment reconciliation read durable storage to recover missed hydration and other-tab changes, without taking the wallet lock when there is nothing to write. If the request-history preflight read fails, it enters the SDK lock to retry activation; Retry saving can therefore restore the binding without waiting for a background refresh. Actual writes reread and merge under the lock. Unchanged content retains its React state reference instead of redrawing Activity.

Older flat keys have no trustworthy owner and are never imported into a wallet namespace. They are obsolete UI metadata only: the wallet keyfile, coins, proofs and pending signed payments are unchanged. Old flat request history, queues and contact cards therefore do not appear after this storage-format change. Cleanup removes those obsolete flat keys and explicitly retired namespaces without reading their payloads; Retry clearing attempts the remaining work. A recovered store can complete cleanup even if the old values were unreadable, and cleanup cannot delete the new wallet’s metadata.

The keyfile is the whole wallet, kept unencrypted in `localStorage` by the wasm wallet (see [the wallet lifecycle](../docs/wallet.md)); clearing the site's data loses it, and the words then restore it from the courier backup. Any number of tabs can have the wallet open (in a browser with Web Locks and IndexedDB, as every current one has). Each call into the wallet holds a Web Lock, and starts from the keyfile the last call in any tab saved: that keyfile is kept in IndexedDB too (`glass-wallet`) with a count of saves, also kept in `localStorage`, since one tab can read another's `localStorage` write late; a tab that finds a newer one opens the wallet again from it first, and a keyfile saved by a call whose tab closed before sharing it counts as the newest. So no tab signs from, or saves over, a state another tab has moved on from, and every tab's Activity follows. The tabs on screen run the background cycle, and a hidden one only when no tab has run it for a while (`glass_cycled_at`), so a hidden tab's slowed timers do not hold payments up. (A lock held for as long as a tab is open would pick one too, but WebKit then never finishes reloading that tab.) The requests, queued payments and names the app keeps in `localStorage` follow other tabs' changes too. When a stored wallet cannot be opened (the network, say), the app stays on it with the reason and Retry rather than going to the login, and a new wallet is never made over a stored one: only a saved wallet file replaces it. A keyfile in a format this app cannot read (an older one) holds nothing it can spend, so that one goes to the login, where Create or a saved file replaces it. Create in a tab opened before another tab made this browser's wallet opens that wallet, and keeps what that tab keeps (its queued payments, requests and contact card); only a wallet still unused starts afresh.

Automatic cross-tab reloads use the existing wallet's `reopen` method. When
only retry metadata and revision changed, the replacement retains that session's
backup bookkeeping instead of uploading the encrypted wallet again. Real wallet
changes still make a backup due, failed uploads stay due, and a fresh page open
keeps the normal once-per-session backup.

## Loading without waiting

Nothing on screen waits for the wasm (about 320 KB compressed: `scripts/build-wasm.sh` builds it for size, with libsecp256k1's small tables and URL parsing for ASCII hostnames only), which loads underneath:

- a stored wallet renders at once with the balance, history and BTC price it last showed, kept in `localStorage` next to the keyfile;
- without a stored wallet, `index.html` carries the login screen and a new wallet's Activity prerendered (`client/src/login.jsx`, `client/src/shell.jsx`, rendered by `build.mjs`), so both show before any script runs: Create swaps in the wallet at once, and the app takes over from the last tap when its script arrives. A wallet is made in the background meanwhile, marked unused in IndexedDB first, and only where that mark is kept: a restore could never replace one made without it, so where IndexedDB fails Create makes the wallet instead. Until it can issue a request, the Request screen shows a payment link instead (`?pay-link#…`, see [Gifts and payment links](#gifts-and-payment-links)): whoever opens it goes straight to the amount, and the wallet posts its request through the courier as soon as it has one; a payment confirmed before then goes out when it arrives, and gives up after ten minutes without one. The link works only with this app on the same origin. A stored wallet or a gift link hides the prerendered screens before the first paint;
- a gift link (`#gift=…`) opens the wallet screen at once with a banner; a browser that already has a wallet keeps it, and the gift is swept into that wallet. One with none shows the gift landing instead (see [Gifts and payment links](#gifts-and-payment-links)), and Create a new wallet here makes the wallet behind the banner;
- the wallet always keeps three payment requests issued ahead (`glass_next_request`, in each tab's `sessionStorage`, so two tabs never hand out one address), so a new amount or message takes one at once too; its address is issued and saved in the keyfile like any other, so the Request screen shows its QR in the first frame and issues the next behind it;
- a payment returns to Activity as the slide completes: its pending row appears there and the balance flashes; a failure shows as a banner there with a retry. A payment the wallet made whose publisher did not answer is not retried, which would pay twice: the banner says it is being sent, and the background cycle sends the same sigil again until the publisher's receipt is in. If publishing failed before a sigil was signed (the vRPC or the publisher out of reach), the cycle publishes the payment once they answer. A proof the payee's courier did not take (the row says "Not delivered, retrying") is posted again on every cycle until it does.

The build (`build.mjs`) names everything under `dist/assets/` by content hash and writes brotli and gzip copies; `server.js` serves those with a one-year immutable cache and revalidates `index.html`, which preloads the bundle and the wasm and carries the stylesheet and `client/network.json` inline. Each page carries a Content-Security-Policy meta tag the build writes: scripts only from the site itself, the page's own inline scripts by their SHA-256 hashes, and `'wasm-unsafe-eval'` for the wallet, with `object-src 'none'` and `base-uri 'none'` (connections are left open, since couriers are the user's to add). `server.js` adds `frame-ancestors 'none'` and `X-Frame-Options: DENY` to every file it serves, so no other site can frame the wallet; a header only, since a meta tag cannot set it, so any other server for `dist/` should send them too. It also sends `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` (a payment link's query and the page's address go nowhere) and a `Permissions-Policy` that leaves only the camera (QR scanning) to the page. `server.js` logs no requests, so a `?pay=` query from the `web+scsv` handler is not logged here; a proxy in front logs what it is set to log.

The browser bootstrap and storage adapters live in `client-wallet.js`.
`wallet-driver.js` owns the serialized SDK queue, payment submission, history,
and background maintenance; `gift-claims.js` owns gift recovery orchestration.
Node tests import these production modules directly with controlled browser
and SDK adapters. The retry pause remains separate from the signed keyfile.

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

Open http://localhost:3000. `client/network.json` points the wallet at that node and its courier; it is built into `dist/index.html`, so rebuild after editing it. To try Get coins locally, run `glass faucet --config <file>` with `[faucet] welcome_addr` set to a loopback listener (see [the example config](../config/glass_coins.example.toml)). Point the app server's `FAUCET_WELCOME_URL` at that listener's `/welcome`, and configure `"faucet": "<faucet URL>"` and `"captcha": "<app-server URL>/create"` in `client/network.json`. Rebuild the app after changing that file. No OAuth provider is needed for welcome submission. To offer sign-in claims instead or as well, configure `[faucet.github]`, `[faucet.google]` or `[faucet.x]` with its provider's OAuth `client_id` and supply its secret in the config or `GLASS_FAUCET_<PROVIDER>_SECRET` environment variable. For a custom OAuth endpoint, set its `auth_url`, `token_url` and `userinfo_url` as described in the faucet config. Add the faucet URL to `client/network.json`; sign-in claims need no `captcha` entry or app-server welcome listener. Configure the OAuth callback as `<faucet URL>/callback/<provider>`, and open the wallet on the faucet's site so the sign-in's same-site check accepts it.

## Metrics

Anonymous onboarding metrics are off unless `client/network.json` has a `metrics` key, the URL of a wallet server's `/metrics` (`https://example.org/metrics`); the checked-in file has none, so local and self-hosted builds send nothing, and only [the deploy](#deploy) sets it, to the demo host's own server. With it, the app (`client/src/metrics.js`) sends a bare `POST <metrics>/<milestone>`, with no body, the first time the wallet in this browser reaches each of four milestones: `wallet_created` (Create, or a gift link that made the wallet), `first_coin_received` (a coin credited from a courier or a proof file), `first_payment_sent` (a payment of its own on-chain) and `backup_restored` (the 12 words restored a wallet from its backup). A flag per milestone in `localStorage` (`glass_metric_<milestone>`) keeps each to once, so clearing the site's data counts them again. Nothing else is sent: no wallet id, address, amount, courier or time. A failed request is not retried and never touches the wallet. They go to the wallet server, not a courier, since a wallet may use another courier or none.

`server.js` answers `POST /metrics/<milestone>` for those four names only (404 for any other) with 204, ignoring any body and keeping no address or header, and adds one to that milestone's count for the day (UTC). `GET /metrics` returns the counts, `{ "2026-11-05": { "wallet_created": 3, … } }`. They are saved to `METRICS_FILE` (default `metrics.json` in the working directory) at most once a second after a count and when the server stops (SIGTERM or SIGINT), through a temporary file renamed over it, and loaded at start; a file that cannot be read or does not hold a JSON object starts the counts afresh. The counts are public to anyone who can reach the server, as is what they count.

## Captcha

Every new wallet starts with coins, minted in the browser without a faucet, paid by the faucet with one, so making wallets is getting coins. Where `client/network.json` has a `captcha` key, the URL of a wallet server's `/create` (`https://example.org/create`), a new wallet asks it first (`client/src/captcha.js`): the first three wallets a client makes in a day (UTC) go ahead, and after those it answers with a proof-of-work challenge, solved in a worker (`client/src/captcha-worker.js`, a fraction of a second on a desktop, longer on a phone) and sent back. The checked-in file has no `captcha`, so local and self-hosted builds behave as before, and only [the deploy](#deploy) sets it.

Without a faucet, Create reads Verify you're human once the server asks for the captcha; a tap solves it and asks again with the solution, and the wallet is made and minted once the server accepts it. The wallet is then not made ahead on the login screen (its coins would be minted before the server allowed it), so Create makes it at the tap, as where IndexedDB fails, and a Create tapped on the prerendered login waits for the app; and a gift's new wallet is not minted coins at all: the gift is what it gets.

With a faucet, nothing is minted here, so a wallet is made ahead and Create shows it at once, as without a captcha. Once Create (or a gift link) has taken the new wallet, it sends the server the request the faucet pays (see [Get coins](#get-coins)), solving the challenge itself if asked (no one is asked to tap: a wallet already made has nothing to wait for), and the server, once it lets the wallet through, asks the faucet's welcome listener (`FAUCET_WELCOME_URL`, e.g. `http://127.0.0.1:8141/welcome`: [`[faucet] welcome_addr`](../docs/wallet.md#faucet), loopback only) to pay it ₿ 5. The faucet queues it and pays the queue in batches, many new wallets on one sigil, so the welcome shows as Announced from Faucet once its sigil is accepted (seconds when the faucet is idle, after the faucet's last payout lands in a burst) and in the balance once it lands. A wallet whose welcome fails starts at ₿ 0. Clicking Get coins submits the existing wallet's saved payment request directly to the app server's `/welcome-retry` endpoint. There is no separate retry/status button or balance gate. When login providers are configured, their sign-in choices remain available in a popover. The app solves the required proof-of-work challenge under the hood and disables Get coins while the request is in flight, without a progress notice. It shows acceptance for new or pending payments, stays silent for proof redelivery, and reports failures in the wallet's notice banner. Concurrent clicks share one submission; after a failure, click Get coins again for the same saved address. Acceptance acknowledges the request, not a new payout or spendable balance. A queued address is reused, and an already-paid address schedules recovery of its existing proof without issuing another coin, even when the faucet has no balance left. Recovery does not replenish a spent welcome. Retries always require a proof-of-work challenge without consuming free creations.

The challenges are [ALTCHA](https://altcha.org)'s, self-hosted: `server.js` makes and checks them with `altcha-lib` (MIT; its notice heads the worker the build writes), PBKDF2-SHA-256 signed with an HMAC key, and nothing goes to a third party. `server.js` answers `POST /create` (`{ request }`, the request for the faucet's welcome, where there is a faucet) with `{ welcome }` when the wallet may be made, `welcome` whether the faucet queued its welcome (with the faucet's `payment_status` when it accepted, see [Get coins](#get-coins)), else `{ challenge }`; the client sends back `{ challenge, solution, request }`. Any other body than `application/json` is refused (415): such a request needs a CORS preflight, which the server never grants, so another site cannot use up a visitor's free creates. A challenge expires after ten minutes and counts once: the server keeps the solved ones' nonces (the last 10 000) in memory. The key is `CAPTCHA_HMAC_KEY` in the environment (any string); without it the server makes a random one at start, and a challenge handed out before a restart then no longer verifies. The count is kept in memory only, by an HMAC of the client's address under a key made at start and never stored, for at most 100 000 addresses a day (any further one needs the captcha), and resets each day and on restart. The client's address is the last entry of `X-Forwarded-For` when the request comes from this host (Caddy, which sets it to the address it saw), and the connection's address otherwise; an IPv6 address counts by its /64, the block one subscriber holds.

This is a speed bump, not a limit: `mint` is unbacked demo issuance, which the CLI or a modified client can call without asking anyone; a script can call `/create` and solve the challenge as the app does, so the faucet cannot tell the app from a script, and each welcome it pays costs one free create or one solved challenge; and an address with many users behind it shares the count.

`server.js` uses the exported `createAdmissionHandler` factory in
`create-handler.js`; production and concurrency tests share the same handler,
with verification, challenge generation and listener submission supplied as
async dependencies.

Initial `/create` submissions remember admitted faucet-request hashes for the
current UTC day, up to 100,000 requests. Concurrent or repeated submissions of
the same initial request replay its original result, including a failed or
lost listener response, without submitting to the listener again. In-flight
submissions share one result. Admission is rechecked after proof verification
and challenge creation. A failed initial result also remains cached; retrying
the listener requires `/welcome-retry` and its captcha. Beyond the bound,
requests are not remembered. This memory resets on restart; existing wallets recover through `/welcome-retry`, which never
spends free creates and requires its own captcha exchange on every attempt.

## Deploy

[The deploy workflow](../.github/workflows/deploy.yml) builds the app with the node and rolls both out to the demo host; units and Caddyfile are in [`deploy/`](../deploy). Where the host was once reached at another address (its bare IP address, before it had a name), the `DEPLOY_FORMER_HOST` variable has Caddy send that address's visitors on to the present one; a wallet saved in the browser under the old address does not come along, since storage is per origin, and is restored from its words. It sets `metrics`, `captcha` and `faucet` in the `network.json` it builds to the demo host's `/metrics`, `/create` and `/faucet`, and the app's unit keeps the counts in `/var/lib/glasscoins/app/metrics.json`, outside the app directory each deploy replaces. It also runs [the faucet](../docs/wallet.md#faucet) ([`deploy/glasscoins-faucet.service`](../deploy/glasscoins-faucet.service), configured by the `[faucet]` section of [`deploy/glass_coins.toml`](../deploy/glass_coins.toml)) with whichever sign-ins the repository's variables configure (`FAUCET_GITHUB_CLIENT_ID`, `FAUCET_GOOGLE_CLIENT_ID`, `FAUCET_X_CLIENT_ID` with their `FAUCET_<PROVIDER>_SECRET` secrets, and `FAUCET_GOOGLE_PRIVATE_CLIENT_ID`, which also installs the proof verifier, [`deploy/glasscoins-verifier.service`](../deploy/glasscoins-verifier.service); the job always builds the prover into `dist/private/`). With none set it runs in welcomes-only mode: new wallets are paid ₿ 5 through its welcome listener on `127.0.0.1:8141` (which Caddy does not proxy; the app unit's `FAUCET_WELCOME_URL` names it) and Get coins directly submits to the app server's welcome retry endpoint once its capability check succeeds. The first start mints the faucet's own balance, and a node data directory that has to start over takes the faucet's with it.

Shared Caddy deployment uses [`deploy/caddy-transaction.sh`](../deploy/caddy-transaction.sh).
The main workflow installs and health-checks the app first, then installs,
validates and activates Caddy under the host lock. The host checks HTTPS for
`/network.json`, then [`caddy-transaction-client.py`](../deploy/caddy-transaction-client.py)
checks that endpoint from the runner, outside the server. The host keeps its lock
and rollback snapshot while waiting for the runner's acceptance. Rejection,
disconnection or a 120-second acceptance timeout triggers rollback. Certificate
issuance gets bounded retries on both checks. Node endpoint checks (`/vrpc`,
`/validator`, `/courier`) run separately after acceptance: a node outage fails the
job without rolling back Caddy.

A root-only version-3 snapshot records the previous active state, systemd
InvocationID, enablement, asset types and activation phase, plus the HTTPS origin
and post-activation InvocationID. Binary, unit and configuration symlinks are
preserved as symlinks, including a masked unit's `/dev/null` link. Binary and unit
links also save regular target contents for change detection, so relative links
compare correctly after moving into the snapshot. These optional comparison
copies do not change version-3 recovery: restoration still uses the links
themselves, and existing records remain recoverable. Older versions
and incomplete records are refused without changing the service; inspect them
before recovery. Binary/unit changes or a missing admin socket restart;
configuration changes reload, and an inactive service starts. Activity and
InvocationID queries must succeed before saving a baseline or choosing
activation. Failed or malformed identity reads abort instead of being treated
as a different daemon. A successful empty or zero ID is recorded as `unknown`,
preserving conservative recovery for genuinely unavailable identities. Activity
query errors, unknown responses and startup/shutdown transitions abort instead
of being treated as inactivity. Enablement is
changed only after outside acceptance is durably recorded as `healthy`. An
enablement failure reports an error while leaving the accepted generation
running and its record intact; `recover` retries enablement and cleanup without
rolling back that generation. Previously runtime-enabled units remain
runtime-enabled; static, linked and unfamiliar existing-unit enablement is left
alone rather than assumed disabled. A missing unit can be enabled on first
install, even when `is-enabled` prints nothing. Under systemd's normal
[unit load path](https://www.freedesktop.org/software/systemd/man/258/systemd.unit.html#Unit%20File%20Load%20Path),
`/etc/systemd/system` precedes `/run/systemd/system`. The installed unit therefore
takes priority over a runtime mask; the deploy leaves that mask intact so
restoring an absent `/etc` unit exposes the original mask again.

Validation and other preparation failures restore the previous files without
restarting a still-active daemon whose InvocationID matches the snapshot. After
a reboot or other restart, that identity differs, so restoration activates the
restored files instead of assuming the old daemon is still serving. Identity
lookups are needed only to preserve an active original daemon in a prepared
transaction. Rollback after a runtime attempt restores the old generation
without querying the candidate's identity. For a previously active service, it
restores the complete asset set and reloads systemd before interrupting the
active daemon. For a previously inactive service, it stops any candidate before
restoring files; a recovery failure also retries stopping it when activity is
active or unreadable. It validates the restored Caddy configuration only when
starting or restarting Caddy. Keeping the original invocation running needs no
new validation, so a broken shared `sites/*.caddy` file cannot strand a recovery
record and block its owning installer from repairing that file. If recovery fails,
a previously active site's running daemon is left serving. A best-effort start
of a previously active site is allowed only after all assets were restored and
validation succeeded; a partial restore or validation failure retains the
record without starting a mixture of generations. The failure remains fatal
and the snapshot remains available for another attempt. Recovery cannot
guarantee availability if restoring files or starting the service itself fails.

Recovery commands write both output streams to the root-only last-attempt log
`/var/lib/caddy-deploy/recovery.log` (mode 0600), independently of SSH. Diagnostics
are forwarded to the caller only after recovery finishes, on a best-effort basis.
A closed SSH pipe therefore cannot interrupt validation or service restoration.
If the log cannot be opened, recovery discards output rather than depending on
the SSH connection. The log is overwritten on each recovery attempt.

An interrupted activation first queries identity and activity state. A failed
or malformed preflight response leaves the installed generation and its record
unchanged for a later attempt. After this preflight succeeds, it retries the installed generation
once, with both HTTPS checks; a recorded post-activation invocation that is
still running needs no restart. A failed retry rolls back and ends the deploy
instead of immediately reinstalling the same failing generation. A successful
retry completes that pending generation; if the new job requested different
files or version, it returns exit 75 and asks for another deploy to install them.
A pending activation's HTTPS origin must match the requested origin before any runtime
change or outside acceptance handshake. A mismatch returns exit 75 with the
record and installation unchanged; resume using the original origin, or run
explicit `recover` before deploying a new origin. Outside acceptance
is recorded durably as `healthy` before cleanup. Both normal deploy retry and
explicit `recover` finish enablement and retire a `healthy` record, never
downgrade it.

If the post-activation identity read fails after health checks, the candidate
and its durable activation intent are retained for a later retry; the metadata
error does not undo successful runtime work. Manifest updates and outside
acceptance still run within the rollback boundary after a successful read.

A completed record is atomically retired before its files are removed. Later
transactions sweep abandoned preparation and retired snapshot directories under
the same lock. The helper persists outside the stage directory; recovery is
available as `sudo /usr/local/sbin/glasscoins-caddy-transaction recover`.
Its `recover-l2-caddy.sh` dependency is installed alongside it before the main
helper is published, so explicit recovery also works after staging is removed.
With no snapshot it is a no-op. An unfinished snapshot restores the previous
generation; an accepted snapshot only needs enablement completion and cleanup.

Caddy imports `/etc/caddy/sites/*.caddy` and exposes its admin endpoint only
on `/run/caddy/admin.sock`, inside a mode-0700 runtime directory. Other site
installers must hold the same host lock and refuse changes while a recovery
snapshot exists. The main deployment owns the transition from an older
admin-off host. See [Caddy's admin documentation](https://caddyserver.com/docs/caddyfile/options#admin).

**The validator-sequenced network.** On the `validator-demo` branch, [the deploy workflow](../.github/workflows/deploy-l2.yml) is a second workflow beside main's: a standalone demo of validator sequencing, triggered only by that branch (and by hand), running in the `l2-demo` GitHub Environment and rolling out only a second network beside the first on the same host. It never installs or restarts the first network's node, app, faucet, config or data, and only adds the site import to `/etc/caddy/Caddyfile` if absent, so a push to that branch cannot change the web wallet main deploys. It installs: a second node ([`deploy/glass_coins_l2.toml`](../deploy/glass_coins_l2.toml), [`glasscoins-node-l2.service`](../deploy/glasscoins-node-l2.service), the binary as `/usr/local/bin/glass-l2`) running `sequencing = "validator"` with a two-second block time, its own data directory under `/var/lib/glasscoins/node-l2`, its own DA marker and its services on `127.0.0.2:9280`–`9330` (a loopback address of its own, so the other nodes on the host, all on `127.0.0.1`, cannot take its ports; the job refuses to install while any of them is held by another process); a build of this app with a `network.json` of its own (`"sequencing": "validator"`, that network's validator and publisher keys, every endpoint under `https://<host>:8443`), served by a second `server.js` on `127.0.0.2:3001` ([`glasscoins-app-l2.service`](../deploy/glasscoins-app-l2.service), its own metrics file under `/var/lib/glasscoins/app-l2`, no faucet: new wallets mint their starting coins in the browser); and Caddy's site for both on port 8443 of the same address ([`deploy/l2.caddy`](../deploy/l2.caddy)), installed as `/etc/caddy/sites/l2.caddy`. That site shares the first site's certificate (the ACME challenges still run on 80 and 443), and the host's firewall has to let 8443 in.

The L2 site installer saves the shared main config and existing L2 site,
validates the replacement, and gracefully reloads Caddy. Failure restores both
files and reloads the old configuration. It never restarts Caddy and refuses a
host without the private admin socket, a reload-capable unit, or with a pending
main recovery snapshot. The durable `.l2-rollback` snapshot is recovered under
both deployments' shared lock before installing another generation. Recovery
reloads a running Caddy; if Caddy is stopped, it restores and validates the
files and leaves activation to main deployment or main recovery. A failed live
reload retains the snapshot for another attempt. Recovery must successfully
query a stable Caddy `ActiveState`; query failures, empty results and
activating/deactivating or unrecognized states retain the record and fail rather
than assuming Caddy is stopped. An active/reloading/refreshing service reloads the restored files;
only confirmed inactive/failed states skip reload.

The `l2-demo` Environment holds everything the job uses: `DEPLOY_HOST` and `DEPLOY_HOST_KEY`, `DEPLOY_SSH_KEY`, the `L2_VALIDATOR_PUBKEY` and `L2_PUBLISHER_PUBKEY` variables (x-only public keys, hex), the `GLASS_L2_VALIDATOR_SECRET` and `GLASS_L2_PUBLISHER_SECRET` secrets they derive from (32-byte secrets, hex), and `GLASS_L2_DA_SECRET`, a funded Mutinynet key of this network's own; the job's first step fails naming whatever is unset. The keys are this network's own, never the demo keys. A key pair can be made with `openssl ecparam -name secp256k1 -genkey -noout | openssl ec -text -noout`: the secret is `priv`'s 32 bytes (drop a leading `00`), the x-only public key the 32 bytes after `pub`'s leading `04`. The workflow passes all three secrets through `node-l2.env`, installed as root with group `glasscoins` and mode 0640. The node reads them from its environment; they never enter its command-line arguments. Config substitution handles public keys alone. Local staging uses a private temporary directory and an EXIT cleanup trap; all remote install inputs (the binary, app, config and units) share a root-owned `mktemp` directory removed by an always-run cleanup step, including after failed copies or installs. The job expects a host `main`'s deploy has set up (the `glasscoins` user, Caddy and the certificate) and fails before touching anything otherwise.

Setup requires the operator's SSH client to trust the target host. Before
writing GitHub Environment settings or secrets, it reads the server's Ed25519
public host key through that authenticated SSH connection with strict host
checking, validates the key, and pins it for the runner's target host. It
never trusts a fresh unauthenticated key scan or blindly copies another
deployment's host pin. A failed read or invalid key stops setup before any
GitHub mutation.

The workflow requires `L2_SCAN_START_HEIGHT` in the `l2-demo` Environment and
substitutes it into `scan_start_height`. Set it to the verified first-batch
height (or an earlier origin); for a new network, choose a height before its
first publication. Do not replace an existing network's origin with the current
tip. `deploy/setup-l2-demo.sh --scan-start-height HEIGHT` sets it, and subsequent
runs reuse the saved variable. The workflow waits up to 30 minutes for node
readiness. Exit errors or repeated systemd restarts fail promptly, including
non-65 auto-restart loops; a slow, uninterrupted catch-up may use the full
30-minute deadline. The L2 workflow uses its own concurrency group.
Setup on another machine refuses to generate replacement keys for an existing
network. An established identity remains pinned across failed deployments.
Legacy installed configs without `scan_start_height` may adopt the explicitly
verified Environment origin while preserving both signing keys and marker.

The install keeps a private `l2-config-pending` snapshot until readiness succeeds.
A readiness timeout leaves the candidate configuration and node running so
catch-up can continue; it does not stop or roll back the node. Retrying that
identity can also install corrections to nonidentity settings. The snapshot
records both the earlier config and the intended candidate before installation;
retries authorize against those durable identities even if the installed TOML
is missing or damaged. Config and environment files are installed through
sibling temporary files and atomic renames so a failed copy leaves the previous
file intact. Signed logs and queued sigils are not moved during such a repair. For an
unfinished first installation, a complete installed identity is checked before
trusting its intent pin. Older failed cutovers that left a different bootable
config cannot overwrite activity under that config: a changed identity must
pass the stopped-state checks again, while retrying the complete installed
identity preserves its data. Missing/incomplete files remain repairable from
the durable pin.

Older pending snapshots without a candidate pin can use their original config
when it has an explicit origin. A legacy original without an origin additionally
requires an intact installed config with an explicit matching origin; otherwise
restore the verified config before retrying, rather than guessing an adopted
origin or deleting node data. Quoted and dotted TOML identity keys are compared
in the same namespace as bare keys. Unsupported key/table encodings or multiline
values fail closed; only a genuinely missing legacy origin is adopted.

A mistaken first origin or public key can be corrected through setup and the
workflow without deleting files by hand. This requires a pending first install
with no earlier config in its snapshot. The shared read-only
`deploy/check-l2-uncommitted.py` check permits only known genesis ledger files,
scan checkpoints and an empty initialized publisher SQLite cache. SQLite reads
use a private copy opened writable to allow its WAL/SHM setup; the node's
original files remain unchanged. Any signed log, pending queue (including a temporary write), history beyond genesis,
courier state, unknown file, incompatible format or unreadable state refuses
replacement. The installer checks before stopping the first attempt and again
while it is stopped; if signed activity appeared during that interval, it
restarts the original process and refuses the change. Otherwise it removes the
old TOML from the enabled unit's boot path before moving the unused data
directory into a dated backup or publishing the corrected candidate pin. A
reboot or interrupted copy therefore cannot start the old identity against the
reset directory. The corrected config starts with fresh data once installation
finishes. The existing pruning policy removes those backups after seven
days. No ledger, queue, signed-log or protocol format changes are involved.

Setup requires strict host authentication on every SSH call, preserves existing
Environment protections, and watches only the URL returned by its dispatch.
If the installed gh cannot return that URL, inspect Actions manually. Main-site
reachability failures stop verification.

Exit-65 recovery stops the node and rebuilds the shared `archive/` ledger in
place. It retains the signed publisher log (`bundles.jsonl`) and pending queue
(`queue.bin`), moves the other ledger files into a unique backup directory, and
leaves courier mailboxes and backups untouched. Retained blocks, including
unposted blocks, are replayed before sequencing resumes. An incompatible signed
log stops startup rather than being discarded. This applies to format and
consensus upgrades as well as reorganisation recovery.

The L2 app archive includes the runtime's local modules, including
`create-handler.js`. Its package regression executes the workflow's tar recipe,
extracts it, starts the real server and handler, and checks local HTTP endpoints.
Only bare npm dependencies are stand-ins; the smoke does not test ALTCHA
cryptography, rebuild WASM, or perform a deployment.

No deployment is performed by the local regression checks:
`python3 -m unittest discover -s deploy/tests` exercises staging with fake SSH
and SCP commands, literal remote stdin payloads, copy failure, cleanup,
identity guards, simulated clocks and systemd restarts, the exact exit-65 gate,
stop-before-reset ordering, dated backups, and Caddy reload/rollback.
`cargo test --locked -p glass-cli --test deploy_l2_startup` runs the real node
binary with offline memory DA and the L2 deployment configuration adapted to
local paths and test keys. It checks the deployment checker against files the
node actually created, before and after the genesis scan checkpoint. This test
also runs in the mandatory `cargo test --locked` CI step: a new ledger or
publisher startup file, sidecar format or publisher index schema must stay
compatible with the checker or fail the test. The test disables the courier and
explorer and fails at the first service bind, so it does not cover files those
services write; the checker refuses courier data regardless, so such a file
fails closed (correction then needs operator inspection) rather than being
caught in CI. The Python fixtures alone do not check that compatibility.
`node --test client/src/explorer-data.test.mjs` checks refresh of older explorer
pages and prevents a DA landing count from being labelled an L2 ordinal.
Explorer polling refreshes every opened page; byte-limited short pages do not
imply the end of history.

Upgrade the publisher before the wallets. A publisher without receipts answers `200 accepted`, which a receipt-aware wallet rejects as malformed after the publisher has queued the sigil. Nothing is lost: the wallet keeps the sigil pending and resends it on every `publish`. But every retry fails the same way until the publisher is upgraded (then it answers with a receipt) or the sigil lands (then it answers `409 in-ledger`), and until then the payments show as pending.

Gift recovery regression checks (no services or browser required):

```sh
node --test web/client/src/gifts.test.mjs web/client/src/given-gifts.test.mjs # from the repository root
```

After building the WASM package, verify the actual gift error, automatic
reload, and imported pending-publication boundaries as CI does:

```sh
node --test web/client/src/gift-wasm.test.mjs web/client/src/reload-wasm.test.mjs web/client/src/pending-import-wasm.test.mjs
```

The app server's `GET /welcome-retry` capability endpoint hides welcome submission when `FAUCET_WELCOME_URL` is absent; missing `captcha` configuration also hides that action. `GET <faucet>/status` independently discovers login providers. Neither check creates a wallet payment request, polls periodically, clears a payment notice, nor applies a balance gate to proof recovery. Checks run on mounting, reconnect and returning to the visible page. `POST /welcome-retry` uses the same challenge exchange as `/create`; every explicit submission remains challenged and leaves the daily free-create count unchanged.

A refused welcome returns `{ welcome: false, error }`, with `error` equal to `disabled`, `request`, `empty`, `full` or `unavailable`. The UI explains what must change: fix configuration/request settings, wait for the faucet to be refilled, wait for queue capacity, or wait for service connectivity. It does not promise that repeating the challenge in a minute will work. Hard configuration or request errors hide the welcome action until the next capability check; the error notice remains visible. Empty/full errors do not globally disable recovery for other already-paid addresses. Idempotency is enforced by the faucet using the saved recipient address. Restoring in another browser or clearing site data may issue a new address and receive another welcome; this is not a per-wallet issuance limit.

Get coins reports the faucet admission status: `new` queues a first welcome payment, `pending` keeps a payment already queued or made whose proof is not yet delivered, and `redelivering` schedules proof redelivery for a payment already delivered. The app shows notices for new and pending payments, and stays silent during submission and proof redelivery. None confirms receipt by the wallet. Older servers without a status receive a neutral acceptance notice. This additive HTTP field changes no signing, persistence or payment decisions.

If a gift coin was created before a durable-storage publisher refusal, its
link still opens and remains saved. Activity shows the paused publication and
manual retry. Retry pauses for completed or superseded pending keys are removed
when history is refreshed. The pause identity comes from the saved pending
sigil, so imported CLI keyfiles without sent-history rows also pause on a typed
permanent publisher refusal and retain the same signed transaction for manual retry.

Activity shows one incoming payment per coin identifier, using its most
recently retained candidate. Replacement candidates remain separate in the
wallet for verification, and duplicates do not consume the Activity row limit.
The production snapshot mapping is in `client/src/activity.js`; its regressions
import that module directly, without extracting or evaluating browser source.

Activity uses each transfer's independent confirmation progress. A coin handed
to its courier while pending remains Preconfirmed until publication verifies,
then shows L2 confirmed, and is completed after the sender's ratchet. Courier
delivery failure is shown alongside that progress and pending deliveries retry
on each cycle without waiting for the ratchet. After ratcheting, the cycle also
sends the completed proof, even if the pending handoff was delivered. The
persisted `proof_delivered` flag stops repeats after success and keeps failed
proof uploads eligible across reloads. If a pending handoff succeeded, a later
proof failure after ratcheting says “Proof delivery retrying” rather than claiming
the payment was never delivered. A failed replacement pending handoff still says
“Not delivered, retrying”; an expired candidate’s earlier delivery is not delivery
of its replacement. Each payment emits only one `PaymentDelivered` notification. An offline recipient can later receive
either handoff, crediting the coin only once. Incoming candidates are bounded
and their endpoints authenticated by the shared wallet service; an unknown
endpoint or unlanded overflow is deferred without being marked seen; a landed
handoff can be credited directly even when the incoming queue is full.

Run the Activity and status mapping regressions with
`node --test web/client/src/activity.test.mjs web/client/src/transfer-progress.test.js` from the repository root.
