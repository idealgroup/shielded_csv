# Glass Coins web app

Browser wallet over `crates/wallet-wasm`, and a block explorer, served by a small Node.js static file server (`server.js`; any server that serves `dist/` the same way would do). Coin proofs, gift proofs and the messages between contacts travel through the node's courier; nothing in the app keeps state on a server of its own, apart from the anonymous [onboarding metrics](#metrics) and the day's count of wallets made for the [captcha](#captcha), when they are turned on.

The UI is React with [interior.dev](https://www.interior.dev/) components, set in Glass Sans (`client/fonts`: Quicksand, SIL OFL 1.1, cut into the four weights the app uses with a ₿ drawn from its own B, and renamed as the OFL requires of a modified copy), copied as source into `client/src/components/interior` (MIT, see the `LICENSE` there), styled with Tailwind in black and white only: white on black in dark mode, black on white in light mode, no greys or accent colour (errors stay red, and history amounts are green when received and red when sent, as in the wallet before). Every control is an interior component: buttons, links, list rows and the QR are PressDepths (one without depth reads as text), the backup is HoldToConfirm, sending is Slide to Confirm (added to the interior fork, lucidLuckylee/interior; on the keyboard, Enter or Space held until the knob reaches the end), and menus and fields are their Popover and FloatingLabelInput. `client/src/main.jsx` is the app; `client/src/client-wallet.js` drives the wasm wallet. It is one screen with no overlays, sized for the visible area of a small phone (an iPhone mini or SE with the browser's bars), upright: a phone on its side shows "Turn your phone upright" instead (a page cannot lock the orientation outside fullscreen; the manifest asks for portrait where the wallet is installed): the page itself never scrolls, and a long history scrolls in its own area. A segmented control at the bottom, where the thumb is and with nothing under it, switches between Activity (balance and history, with Hold for backup and Explorer just above the bar), Request (two modes, switched by an icon button and remembered: the QR, for whoever is in front of you, on a card that holds the amount and message it asks, with Share on a phone or tablet (Copy on a desktop) under it; and the contacts, for someone elsewhere, as a list to ask from; a tap on the card or on a contact opens the message and Send's number pad; a gear beside the switch opens the courier and Import as pages of the same view; see Request below) and Send, in two steps: first who to pay (the balance in the top section, as Activity shows it, then three tiles, Scan, Paste and Gift (hidden while payments are kept, as a gift is made on its own), a red line under them for a request that does not read, and the contacts as rows in Activity's frame, the same rows Request uses, a contact without a request dimmed and edited by a tap; Paste immediately opens a focused field for pasting or typing a request; Share my contact and Add contact sit in the row above the bar), then the amount (the scheduled payments listed from the top of the top section down to the amount line, each row with its name, address, courier and the payee's message and its amount as Activity formats a sent payment, × dropping it, the one on the pad in bold with its amount as typed, and a tap on another bringing it onto the pad; under them the number pad, with + beside 0 keeping the payment and returning to the first step, and the slide paying them all on one sigil, see below; there is no way back from the pad other than the rows and ×); scanning and gifting show what to do as numbered steps above the bar and Back below; the Gift tile turns the pad into one that makes a gift link). Each sent transfer's history row has a small share button for its coin proof: it opens the system share sheet with the proof file, or saves the file where files cannot be shared. Until the transfer's sigil is on-chain there is no proof, so the button is greyed and a tap or hover opens a popover saying so. While a sent payment's sigil is not on-chain the wallet cannot sign another; a send then offers Queue, which keeps the payment in this browser (`glass_queued` in `localStorage`, not in the keyfile) as a Queued row in Activity. Its button opens a menu: Send opens Send with the request and amount filled in, to confirm with the slide again (a successful send removes the row), and Remove drops it. While a sent payment is still pending, Send is greyed with a line saying to send once the last payment is on-chain. A payment to this wallet shows in Activity as Announced (Announced from Alice when the address it pays is named, as below), on the payer's word alone, as soon as the payer's publisher has accepted it (the payer's announcement in the courier with the publisher's receipt, `incoming()`; the payer's wallet posts it once the sent payment shows as Pending, and again from the background cycle if that failed, so it never holds up the send), not in the balance until its proof arrives and it becomes Received. A payment request is parsed with the static `GlassWallet.parse_request(network, request)`, outside the wallet queue. On a network with withdrawals, Send first checks whether it is a Bitcoin address in the wallet queue; Reading request… stays visible during that wait. Import, in Request's settings, credits the coin a payer's proof file carries. For a courier payment, Share can produce a placeholder because the handoff arrives separately through the courier. For a signed request with direct delivery, Activity shares or saves a recipient-sealed `glass-handoff.txt`. The wallet prepares ciphertext ahead of the tap and marks delivery after a successful share or download. The recipient imports that file with Import a handoff file in Request's settings; the picker offers `.txt` and the CLI's `.handoff` files. Requests bind the deployment, and only sealed handoffs are imported. A wallet from before consensus version 18 cannot be opened on the new deployment to export one again, so resolve earlier handoffs on the earlier deployment before cutover. The background cycle never downloads a proof by itself. Every tab's top section has the same height, so the bar never moves, and the whole wallet is a fixed-height block centred on taller screens. One width rules every tab on every screen: the block is at most 364 px wide, including on a wider phone or desktop, and narrower when the screen or the height available to Request's card (below) requires it. Activity, Request and Send share that cap, so the tab bar, the lists, the pads and the QR stay aligned and narrow together on a short screen rather than the page scrolling (`WalletFrame` in `client/src/shell.jsx`). The 12 backup words are entered and shown in a numbered grid in a modal (`client/src/mnemonic-input.jsx`): paste fills it, words complete from the BIP39 list (`client/src/bip39-english.js`, taken from the `bip39` crate), and unknown words are marked. The words alone restore the wallet, from its encrypted backup at the courier (see Backup).

## Keyboard entry

On a desktop or with a physical keyboard attached, digits enter the amount on
the visible number pad in Send (including gifts and withdrawals) or Request;
Backspace and Delete remove its last digit. The keys use the same balance,
length and fixed-request checks as tapping the pad. Amount entry stays in
whole sats, or cents when dollars are selected. Typing in a request, message
or other text field, browser shortcuts, and keys used in menus or dialogs do
not edit the amount. Enter and Space keep their confirmation behavior.
Run `node --test web/client/src/use-keypad-keyboard.test.mjs` from the repository
root to check keyboard entry, text-field isolation, pane transitions and cleanup.

## Motion

Everything that changes on screen animates, with [Motion](https://motion.dev) as the interior components do, and only through opacity and transforms (a banner's or an annex's height as it opens and closes, and the row of links above the tab bar, which gives its room to Send, are the exceptions). `client/src/motion.jsx` holds the shared timing: the interior components' spring for things that move, and short fades (180 ms in, 120 ms out) for things that change in place. A change of view is a swipe (`Slide`): switching tabs, the top section, the pane and the links above the bar slide in from the new tab's side while the old ones slide out the other way and take no taps, and the tab bar stays put; Request's list, pad and settings pages, and Send's pad, scanner and gift link, swap the same way; Request's card and its field, in the top section, cross-fade. The login and the wallet cross-fade, as do the empty Activity and its history and labels that change in place (Copy, Share, Import, a history row's status). A QR drawn before shows at once; any other (a new visit, amount, message, courier or size) shows its placeholder, white with the shield, in the same frame, never the QR it replaces, while a worker draws it on an OffscreenCanvas (`client/src/qr-worker.js`, over `qr-draw.js`; the page itself draws it only where there is no OffscreenCanvas), and then it comes in from each corner towards the middle, module by module, so drawing a QR never holds up anything on the page. History rows fade in and out while the rest glide into place, banners open and close, and the typed amount pops each digit in. Reduced motion (`MotionConfig reducedMotion="user"`) keeps the fades and drops the movement.

## Requests, several payees, backup

**Request.** Request has two modes, switched by the icon button at the right of its top section (the person in QR mode, the QR in contacts mode) and remembered in this browser (`glass_request_mode`); a new wallet starts in QR mode. Beside the switch a gear opens the settings (below). In QR mode one card runs from the buttons' top down the page, as wide as the tab bar: it is a button like the two beside it (the same border, corners, depth, highlight, press and focus ring, and the same colours: white with a black border and slab, black with white ones in the dark, where the code keeps its white square), except that its outline is a single path with a notch at the top right, where the two buttons sit in the place they have beside the field in contacts mode, the card's padding left of and under them (the buttons are the size of Send's, so they and a field's box start and end on the same lines); at its top left a tag says what the code asks, in a box of the opposite colour (black, white in the dark, as the tab bar's selected segment) as tall as the buttons that keeps the card's padding from the border, the notch and the code and starts on the code's left edge: the amount and then the message as one run of text that wraps under the amount (₿ 0 and "Any amount" by default), the box growing down; and the code fills the card's width below (the card is as tall as the code needs, and a long tag takes its lines from the code only where the height is short). Share, or Copy on a desktop, is alone under the card. In contacts mode the top section is a field, Request from, that filters the contacts by name or takes a pasted contact card (which opens Add contact with it in place), and the pane lists the contacts in Activity's frame, the introductions waiting for a decision first: a tap asks the contact, its pen opens its page, and one still pending (it has not accepted) is dimmed and can only be opened; My card and Add contact are above the tab bar (see [Contacts](#contacts)).

**The pad.** Tapping the card, or a contact, opens one pad: the message the payer sees, in a box of two lines under the top row (60 characters, Paste while empty, × to clear), the amount in Send's place with the currency toggle, the number pad, and one button. From the card it reads Show QR, and takes the amount and message typed (0 asks any amount): a new amount or message asks a new request with the other kept and shows its QR at once (the request issued ahead takes the amount and message, `GlassWallet.with_terms`, a method of the open wallet that signs it again, on its own fresh address, and the next is issued behind it), which replaces the one on show in Activity unless that one was paid; edits made while creation is pending replace the last request that finished, so only the latest unpaid edit remains; with neither, the any-amount request shows again. From a contact the pad starts empty and the button reads Ask Alice (Requests to contacts, below). The request on show stays across tabs and reloads (`glass_shown_request`); the any-amount one stays too, until a payment comes in, so a visit to Request does not issue an address (each is one more for every sync to look up). Reopening the pad while creation is pending uses the amount and message currently shown on the card. On short screens, the pad scrolls below the message so it cannot cover the amount or hide the confirmation button. If saving a newly issued request fails, the pad keeps the amount and message, shows the error, and lets the user retry instead of silently showing the old QR. While a new amount or message waits for its request, the card shows the placeholder and Copy and Share hand out nothing rather than the request it replaces. Each such request is on an address of its own, so the payments received on that address answer it: Activity shows each as a Request row among the transfers by the time it was asked, with its amount and Open, ₿ N paid, or Paid; tapping one shows its QR on Request for that visit without changing the remembered mode, and its bin takes it off the list (the one on show gives way to the any-amount request), though a payment to it still arrives. They are kept in this browser (`glass_requests`), with what each transfer to them brought, by transfer, since the wallet's history the app reads is its latest twenty transfers: a payment that has left it still counts.

**Request's settings.** The gear swaps the pane as picking a contact does, rather than opening a menu over the code: the top field reads Settings, with × back to what was on show (a pad keeps what was typed), the gear is lit, and the pane lists Courier, with the current courier's host, and Import a handoff file, which says how the import went. Rarely needed, they stay off the page until asked for.

**Courier.** Courier, in Request's settings, is a page deeper in the same frame (‹ back to the settings, × out of them): its rows are this network's courier, any courier added in this browser, and No courier, the one the requests name inverted with a check; Add a courier, above the tab bar, takes a new one once it answers. Changing it rewrites the request on show to name the new courier on the same address (`GlassWallet.with_courier`, signed again by the open wallet), so the QR changes at once, and names it in the wallet's cards for every contact, each told in a contact update (`set_contacts_courier`); a contact's own page can name another courier for that contact alone. The choice is remembered in this browser (`glass_courier`), and every courier chosen is pulled from (`glass_couriers`), since a payment to a request issued earlier goes to the courier that request named. With no courier, a request names none: its payer shares a recipient-sealed handoff file using the payment row's share button, and the payee imports it from Request's settings. The wallet's cards then name none either, which tells every contact to pay directly and send nothing; a contact whose card names none is shown as paying directly only, and cannot be asked for a payment. A courier is checked by its health route (`GET /health`), which needs no signature. Gifts keep using this network's courier, whichever courier is chosen, since the link's reader has only that one.

**Several payees on one sigil.** In Send, + beside 0 on the number pad keeps the payment on the pad (once it has a request and an amount it can pay) and returns to the first step for another. While payments are kept, the first step's top section lists them instead of showing the balance, so a tap on a row returns to the pad. On the second step they are listed from the top of the top section down to the amount line, each row with its contact's name or the address it pays, then that address, its courier and the payee's message, and its amount as Activity formats a sent payment, the one on the pad in bold with its amount as it is typed; tapping another brings it onto the pad to check or change (from the pad, its current payment must be payable before it is kept; from the first step, choosing a different kept row drops the unfinished active draft), and × beside it drops it (dropping the pad's own brings the next onto the pad, or begins again when it was the last). The line under the amount gives the total of all of them, and the slide reads how many it pays. The slide validates the active payment and every kept row before paying them in one `payMany` call: each must have a parsed ordinary request and a positive amount, with the total within the balance. An unfinished or failed read cannot become a kept batch entry. A withdrawal or gift is made on its own. A request that names an amount fixes the one on the pad. The payments scheduled stay while another tab is visited and come back where they were, unless Send is opened with a request of its own (Pay again), which starts afresh. A queued payment's draft also keeps its queue ID, so a successful single or batch send removes the original queued row even after another tab was visited. Removing that queued row removes only its payment from a reopened draft: the other payees, their amounts and the selected surviving row stay. If a queued payment was removed or already sent before signing, the refusal names the retired queue IDs and Send immediately removes those entries from the open draft, keeping the selected survivor and its amount, or returning to recipient selection when none remain. Activity also offers Review payments for a draft that has already closed; the draft it gives back leaves out the entries that refusal retired, including one whose removal is still being saved. Only an explicit acknowledgement from `App` accepts the handoff; a missing result is refused on the pad. The slide then reads Sending and Activity opens after 450 ms, while `App` continues the payment or withdrawal in the background. The acknowledgement makes no claim that a payment has been published or settled. A known refusal before Send closes cancels that transition, resets the slide and shows a wrapping error above the amount; a later failure remains available in Activity's banner with its recovery action. Drafts belong to the current wallet session: replacement, including restoring the same identity in a new metadata generation, starts with no scheduled payments. If the send fails before making any payment, Queue transfers matching draft entries into queued rows and updates existing queued payees under their original IDs. An entry is the attempt's own by its intent alone, so a later independent draft stays intact even when it names the same payee and amount, while an amount changed on the pad after the refusal is the amount queued: the entry does not stay behind as a second payment. Clearing an amount to zero refuses the whole Queue action and preserves the draft for correction. If the saved queue cannot be read, Queue also preserves the draft and offers Retry queueing; cached terms are not used as a revision baseline. A failed queue save leaves those queued rows visible in memory with Retry saving; paying or removing one prevents an older save retry from reviving it. A newer Queue edit supersedes older local edits of that ID, including an unsaved creation. Once a creation is saved, a later Queue carrying its ID can only update the saved row, so a row another tab has since paid or removed is not created again. Optimistic updates and save retries also compare the durable terms and an opaque edit token, so an older save cannot overwrite a newer edit from this or another tab. Queue rows gain an optional browser-metadata `edit` token; existing rows without it remain readable and receive one when edited. This changes no keyfile or signed protocol format.

**Pasting a recipient list.** In Send, tap Paste to open the payment request editor, then paste or type the recipients. Put one Glass payment request on each line, or separate them with commas. The list also accepts ordinary shared payment URLs and `scsv:` or `web+scsv:` requests. Blank lines are ignored. Requests can also be separated by commas, so a list can be typed without line breaks. In the editor, each request finished by a comma or a new line becomes a bubble above the field, with × to remove it; Backspace in the empty field brings the last one back to edit, and a `bitcoin:` URI entered alone keeps its own commas. On Done, each piece after a comma in such an entry is put to the parsers Send itself reads with (links, Glass requests and withdrawal destinations). A gift is recognised by its `#gift=` fragment alone. A Lightning invoice must be written as one is or decode, not merely begin as one does, so an expired or wrong-network invoice stays in view while a name such as LNBC Services stays a name, and a piece marked as a request by its scheme (`https://`, `scsv:`, `bitcoin:`, `lightning:`) counts even when it does not read, so a mistyped one is shown for correction. If one is a recipient in its own right, the text is read as a list and refused at the entry that is not an ordinary request, so a second recipient is never lost in a label; a comma typed after a single request is not part of it. Enter adds a line and Done submits. Errors name entries by their place in the list (Entry 3), and their bubbles are outlined in red. A list corrected down to one line that is not an ordinary request is read as a request entered on its own, so a gift link or withdrawal destination still works. If that read fails, the field reopens with the line and the reason. It is still correcting a list, so the next attempt is checked for a repeated recipient and keeps its text if it fails again. A batch holding pasted rows is also checked at the slide, which refuses two payments to one receiving address, such as a contact added again after the list. Removing a row clears that refusal, so the line under the amount shows the new total. It also renews the slide control, so a slide begun before the removal sends nothing. Removing a kept payment abandons a list still being read, which was built from the earlier draft, and leaves a single request read running. The editor reports entry numbers for invalid entries and repeated receiving addresses, including addresses already in the draft. Correct or remove those entries to add the list to the existing review. The review locks requested amounts, marks open requests with Enter amount, and starts on the first open amount if there is one. Pasted rows can be reviewed in any order, and the slide checks every amount and the total before sending.

**Payment outcomes.** The browser driver classifies each failed single or batch payment as made, not made, or unknown before releasing the wallet lock. The SDK’s payment IDs or changes to sent identifiers within that same turn establish a made payment; unrelated history growth in another tab does not. Queue entries are completed only for a successful call or a made outcome. A known refusal uses one recovery handler to build the banner and pad reason. An unknown outcome stays in Activity with Refresh, without offering a new payment from that failure. Queue retirement is checked again inside the payment’s wallet turn before spending. These are browser recovery changes, with no change to signed state or protocol formats.

**Reading a payee.** Paste opens a fresh, focused field with old validation errors cleared. It uses the browser's usual paste control. If a submitted request is invalid, its text and error return to the field for correction. Editing the text clears that error. Reading request… stays visible while a payee is checked. An empty scan returns to the first step with a reason and can be scanned again. A bare address is not a payment: only a request, a contact's card or a `scsv:` link reads. Any failed read keeps the address and amount in the draft, so a withdrawal whose bridge could not be reached is read again when Send next opens. Changing view, selecting another payment or leaving Send cancels the previous read, so its late answer cannot replace the current payee or reopen the pad. Each newly chosen recipient starts with zero amount unless its request fixes one; opening or returning from Gift also clears its amount, so a later payment does not inherit the gift amount.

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

Copy, Share and the QR on Request give the request as a link to this app (a tap on the QR's card opens the pad; Copy copies), `https://<site>/#pay=<request>` (this page's origin and path), so any browser, or a phone's camera app, opens it; after the `#`, the request never reaches the site's server. It opens Send with the request filled in, after Create (or I already have a wallet) for a visitor without one. The app reads it as it loads and takes it out of the address bar at once, as it does a gift's secret, keeping it in memory until a wallet is open. Links in the `?pay=<request>` form, which earlier versions handed out, open the same way. Send's Paste tile, a request typed in its modal, its scanner and Add contact (for a card) read such a link, from any site serving the app, as well as a bare request or a `scsv:` or `web+scsv:` link; over https the app also registers itself for `web+scsv:` links. The CLI takes the request itself or a `scsv:` link, not the https one.

## Gifts

- **Gift** (`/#gift=<secret>`, Send's Gift tile): the giver picks an amount on the pad and slides; the wallet makes a throwaway account (a 16-byte secret, shown as 32 hex digits) and pays it as an ordinary payment (`GlassWallet.give`), its proof going to this network's courier, and the link and its QR show at once, the payment published and the background cycle delivering the proof as for any payee. The secret is in the fragment, never the query, so it reaches no server or log. The link says to treat it like cash: the giver keeps the secret and can spend the coin again before it is swept, and anyone who reads the link, in a messenger or over a shoulder, can sweep first; whoever sweeps first gets the coin. Opening the link (`getGiftLink`, read as the page loads and taken out of the address bar at once) derives the gift account and its address from the secret, pulls the proof from the courier and verifies it as any received coin, and sweeps the account into the wallet in this browser (`GlassWallet.sweep_gift`, `claimGift`): with no wallet here, once the landing below is answered with Create, one is made and its 12 words are shown as ever (Hold for backup); with one, that wallet is kept as it is and the gift comes in as one more payment to a fresh address of it. The sweep is an ordinary payment from the gift account, so it needs the publisher and lands as a sigil: the banner follows it (waiting for the gift while the giver's payment is not on the ledger, then moving it), and the coin shows in Activity as Announced and then Received. The gift account's keyfile and secret stay in this browser (`glass_gift_<address>`, `glass_pending_gift_<address>` in `localStorage`) until the sweep's exact coin is verified in the destination wallet's received history, so a reload resumes every pending gift from its saved signed state instead of signing twice (ratcheting an already-landed sweep before any resubmission, even after the original signing anchor expires); each gift removes only its own entries when finished. Delivery to the courier alone does not show Gift received: the app pulls from the default courier and verifies that coin identifier first, restoring the wallet's usual courier afterward. Failed or deferred receipt keeps the saved gift for retry, while a coin already credited by another tab or the background cycle also completes the claim. The older single `glass_pending_gift` entry has no network label. Even if the page closed before saving a sweep keyfile, the wallet checks for the gift at its address on the active network. An empty mailbox or unavailable courier leaves the secret available for a later retry on the original network. Sweep requests name the network’s default courier even if the wallet’s ordinary requests use another courier or none; a network with no default courier refuses the sweep before starting. The wait for a gift ends after 15 minutes, with a message that it has not arrived. The keyfile is stored unencrypted in the recipient's `localStorage` until the sweep coin is credited, so anyone with access to that browser profile can take the gift meanwhile. Tabs sweep one at a time per gift (a Web Lock on the gift's address). Distinct devices can race before either sweep lands: a queued publisher conflict stays pending, but once validator-attested inclusion proves another copy's sigil won, the losing claim reports already received and clears its dead recovery state. This also applies if the losing copy saved its outgoing payment but never reached signing; a failed lifetime proof alone cannot clear it. A link opened again after its gift was swept, in a second tab or within the courier's 7 days, says "This gift was already received" (the app asks the gift's status first, `giftStatus`, and does not sweep a claimed gift unless this browser's own sweep of it is still being delivered or credited) and removes the pending secret and keyfile. The landing asks the same before it shows its choices: with the coin at the courier its headline names the amount ("You've been sent ₿ 3", as the proof states it, unverified until the sweep), a claimed gift reads "This gift was already redeemed" with an Open the app button and no choices, and one whose coin is not there yet reads "This gift isn't ready yet, try again in a minute" with Retry. The courier keeps a gift's proof for 7 days: a gift not swept by then cannot be, and only the giver or whoever holds the link can take it back before. So the giver's browser keeps each gift it made (`glass_given_gift:<id>` in `localStorage`, secret, amount and time, written before the payment) as a Gift link row in Activity. The saved entry is retained even if sending fails, since the payment may already be signed or submitted and a recovery read can fail too; an unfunded attempt can be removed explicitly. Its button copies the link again or removes the row, and its state follows the gift (`giftStatus`, asked for each unclaimed gift from the refresh at most every 20 s, kept in the entry and only ever moving forward): Gift on its way until the coin is at the courier, Gift link while it can be taken, and Gift received once it is swept, when the row stops offering the link and keeps only Remove; rows older than 7 days drop away. Each gift uses a separate record with a random id, and status replies write independent markers, so stale Activity state in another tab cannot overwrite a gift's secret or regress its status. The older `glass_gifts` array remains readable without being rewritten; its records use stable, domain-separated SHA-256 ids derived from the gift secret, so an old tab reordering that array cannot transfer a removal/status marker to another gift. Earlier index-based markers are ignored because they cannot be safely attributed; a previously hidden old row may reappear. New stable removal markers survive reorder and reload. A `#gift=` link pasted into a tab that is already open reloads the page to open it, and one pasted or typed on Send (a bare `#gift=<secret>` or a link from any site serving the app, scanned as well) is swept into that wallet the same way, with the banner in Activity. A browser with no wallet does not make one for the link: the gift landing ("You've been sent a gift") asks first, with I have a wallet on this phone (Copy link, and to open the wallet and paste the link into Send) and Create a new wallet here, which makes the wallet and sweeps as above. Messengers often open links in their own in-app browser with storage apart from the phone browser's, where a new wallet is easily lost with the gift, so when the user agent looks like one (`inAppBrowser`: Facebook, Instagram, Line, Twitter, TikTok, Snapchat, Telegram, Android's `wv` webview, iOS `Mobile/` without `Safari/`; best effort, it can be wrong either way) the landing warns above the choices and, offers Open in browser on every platform: on Android an `intent://` link carrying the fragment; elsewhere (iOS) the `x-safari-https://` scheme, which iOS 17+ opens Safari with from many webviews, then, if the page is still showing 800 ms later, the share sheet (`navigator.share`), which has Open in Safari, and failing that (no share sheet, or it is dismissed) the link is copied with a line saying to paste it in the browser. The iOS warning says to tap Open in browser and choose Safari in the sheet. Create stays available.


## Explorer

`/explorer` (`client/explorer.html`, `client/src/explorer.jsx`, linked from the foot of Activity's history and from a sent payment's row) shows what the node's [explorer service](../API.md#explorer) serves, in the wallet's style: its top reads "N Blocks", the Shielded CSV blocks (blocks whose transactions carried sigils), with the DA blocks scanned under it. Landed lists the Shielded CSV blocks alone, newest first, numbered among themselves, each with its DA block height beside it (a DA block whose bundles were accepted under two ledger roots, as after a reorganisation, is listed once per root, so the list pages by number). A transaction shows its whole id, linking to the DA chain's explorer (a small arrow after it marks the link), and Wallet key match when a nullifier matches this browser's wallet history (other sigils' keys are not listed), and tapping a block opens its transactions' publications (closing the one open before), as the node reads them from the DA chain, laid out as tappable parts, the length in bytes of the annex or leaf script after them. An annex shows its prefix and data tag; a commit-reveal reveal shows its witness: the signature, the leaf script's key, `OP_CHECKSIG`, `OP_FALSE`, `OP_IF`, the `glass` tag and one token per data push (the commit, which carries no data, is not shown), `OP_ENDIF` and the control block, with the bundle's parts in a second row. The bundle's parts are the same for both: the publisher key, its bundle signature and the bundle's one aggregate response, then per anchor group the anchor and its one-byte count, each nonmatching sigil shown by its first bytes, and a sigil matching a local wallet key split field by field (nullifier, state commitment, public nonce `R`), in the same style as every other part; tapping a part opens a popover saying what it is, with Copy for its bytes; a value shortened with dots shows whole in a hint, tapping it copies it, and copying a selection that takes in any of it copies it whole; Pending, the bundle in the mempool and the sigils the publisher accepted, each with a receipt, that no bundle holds yet (preconfirmed); and Yours, which lists this browser's wallet keys and the locations the node reports for them, opening into the server's claimed anchor, state commitment and public nonce `R`. A sigil in a posted bundle or batch has no `s` of its own, since one aggregate response covers them all; only a sigil in a sequenced block read from the validator's node (`/block/{ordinal}`) also shows its `s`. Only public data is shown: a sigil is a nullifier, a hiding commitment, an anchor and a signature, with no amount, address, payer or payee. Which sigils are yours comes from this browser alone: the wallet keeps its sent payments' nullifiers with its cached history (`glass_app_cache`), and the explorer page reads them there and finds them in the bundles, mempool and blocks it loads like any viewer. Only one in none of those is looked up in the publication index (`/publication/{nullifier}`), once per page load, and that lookup does tell the explorer service the nullifier (the node learns it anyway when the wallet ratchets).

The browser does not verify explorer publications. `/block/{ordinal}` and
`/bundle/{txid}` data are both shown as unverified claims, including when a
server reports `verification: "verified"`. Both transaction details and Yours
label matched commitments and signatures as claims. A matching cached wallet
nullifier identifies only the local key; it authenticates no commitment, anchor,
signature, validator identity, or ledger acceptance in the response.

Under validator sequencing (`"sequencing": "validator"` in `network.json`, which the explorer reads from the service's `/status`) the blocks are the ledger's own, which exist before any DA block carries them, so the first tab reads Blocks and lists them by ordinal, each Sequenced (the validator signed it; no batch carries it yet), Posted (its batch is in the mempool, its transaction listed) or L1-confirmed (n) (its batch landed, n the DA blocks since, with the DA block beside it); a block's row counts its sigils from the block itself. Opening a posted or landed block lays out the batch that carries it the way a bundle is laid out: its framing (the annex prefix and data tag, or the reveal's witness), the first block's ordinal and the batch's aggregate response, then each block's body length, its anchor groups (each anchor and sigil count, then its sigils: another account's by its first bytes, matching wallet keys split into nullifier, claimed state commitment and public nonce `R`; a batch carries no signature of a sigil's own, only that nonce and the one aggregate response for all its sigils), the ledger root after the block, and the validator's signature over the block (its network identity, ordinal, body and root), the only signature over a block, since the validator is its publisher; a sequenced block opens as the block alone (`/block/{ordinal}`), with its length inside a batch, and there each matching sigil shows its full signature (the nonce and `s`), which the validator's node keeps. Pending then holds only the sigils accepted and not yet sequenced, and Yours says which block each of this wallet's sigils is in and where that block stands. Until a batch lands the validator is the only source of its blocks: Sequenced and Posted are its word.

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


## Withdraw

Where `client/network.json` names a `bridge` and its `bridge_key`, Activity's foot has Withdraw on the right, beside Hold for backup (the explorer's link moves into the foot of the history's frame), and it opens Send's first step with Scan and Paste tiles and Enter address or invoice (no Gift tile and no contacts). These accept a Bitcoin address or, when enabled by the bridge, a Lightning invoice or Lightning address; the typed field reads "Address, invoice or name@domain", and here Paste opens it too, empty and focused in the tap (so a phone raises its keyboard and paste menu), rather than reading the clipboard behind the browser's permission prompt. It otherwise reads "Request or address", and a Bitcoin address of the network's chain pasted, typed or scanned on the first step turns the pad into a withdrawal ([withdrawals](../docs/wallet.md#withdrawals); `client/src/withdraw.js`, with the wallet's side in `client-wallet.js` as `withdrawals`). Each of the wallet's withdrawal operations is bound to the wallet it was begun for (`createWithdrawals`): the bridge's status comes back with that wallet's identity, every later call names it, and the call checks inside the wallet's turn that the same wallet is still installed, so a withdrawal that waited behind another tab's restore is refused instead of spending the replacement wallet's coins. Its row in the list over the pad shows the address and what the bridge pays (its least and, when it has one, greatest withdrawal, less the network fee, from the bridge's unsigned `/status`), the line under the amount says the money comes from a demo pool while it lasts, and the slide reads "Slide to withdraw". The pool is whatever the bridge's payout key was funded with; nothing in the app says the coins are backed. An amount outside the bridge's limits is refused on the pad, before any coin is made, since a coin the bridge will not pay is spent all the same. A withdrawal is made on its own, never with other payees on one sigil.

At a bridge with a [post gate](../API.md#post-gate) each new withdrawal takes one token and a public post on X earns a batch. With no token kept, the slide opens the unlock step: the wallet's code and the words the bridge requires, Post on X (X's compose window with the post written, "Unshielding to mainnet from shielded-0112ab… @ShieldedCSV": the chain it pays on, which reads "testnet" on any network whose chain is not Bitcoin's own, the wallet's code, then the required words; it names no amount, since a public post that states one could be matched to a payout of that size, and it can be edited as long as the code and the required words stay), a field for the post's link and Unlock withdrawals. The bridge is told the post and its secret, not where a withdrawal will go, and its refusals (no such post, no code, the account's tokens already taken) show under the field. Once the post is checked, the withdrawal the slide asked for goes out with no second slide, from the pad, so a refusal (the bridge's limits, say) shows its reason there; a Lightning invoice that expired meanwhile returns to the first step for a new one. Only the first check to answer while the withdrawal waits sends it: one answering after Back, after Send closes, after another answer, or for a post step since left and opened again by a new slide sends nothing, and its tokens are kept for the next slide. The tokens derive from the seed and the same post always gives the same ones, so the browser keeps only the post's link, the tokens and how many are used (`glass_withdrawal_tokens` in `localStorage`, by wallet identity, issuer and epoch); a token is handed out and counted as used in one step, under a lock shared by the browser's tabs (`take`), before anything is done with it, so a page closed while its coin is being made, or after the bridge took the claim, does not find the token free on its next load, and two tabs are never handed the same one. Each token is used or not on its own. Whether a token went with a withdrawal is the wallet's to say: it keeps the hash of every token its withdrawals were given (`GlassWallet.withdrawal_token_used`), in the keyfile and the backup, and the browser's record is brought in line with that (`settleTokens`) when a Bitcoin address goes on the pad, after a post is claimed and before recovery. So a restored browser learns which tokens are used without asking the bridge, and a withdrawal another tab makes never decides the fate of this tab's token. If the wallet reports that the bridge will not take a token, which it asks before making any coin, that token is passed over for the next (`withdrawWithTokens`); with none left nothing is sent and the app says the post's withdrawals are used up. A failure after the coin is made names its payment (the wallet's error carries `withdrawalId`), which is how the app tells an attempt that made its coin, followed from Activity, from one that made nothing, shown as a failure with Retry; neither is judged by the wallet's transfer count, which another tab's payment would move. After any other failure the token is given back only if the wallet says it went with no withdrawal, and a reservation nobody finished is given back the same way once no page holds that token's lock: a withdrawal holds its token's own lock, from the browser's lock manager, for as long as it is being made, so a slow one keeps its token however long it takes and a closed page's token comes back at once (`tokenLocks`; where the browser has no lock manager, after two minutes).

Activity shows an on-chain withdrawal as Withdrawing ("Publishing the withdrawal" until its payment is published, "Requesting the Bitcoin payout" while the bridge has not yet confirmed it holds the payout request, which Activity keeps sending, then "Waiting for the Bitcoin payout"), Payout recorded, Withdrawal expired or Withdrawal rejected, from the state the wallet records. Payout recorded appears as soon as the bridge records the payout, even before a transaction is signed. Users can verify receipt in their Bitcoin wallet.

While one is unsettled, each refresh asks the bridge where the claims stand at most every 20 s (`GlassWallet.withdrawals`) and makes any claim the bridge does not hold. An expired or rejected withdrawal is claimed again too, every 5 minutes and at once after a reload (`withdrawalCheckDue`): its replacement may have failed only because the bridge or the publisher was out of reach, which leaves the recorded outcome as it was. Which are unsettled comes from the wallet's own record (`GlassWallet.withdrawal_states`), not from Activity's page of recent transfers, so a withdrawal is followed however many payments came after it. When the bridge refuses a claim for its token and no kept token is left to try, the withdrawal's row says "A post on X is needed to finish this" and offers Unlock, which opens Send on the post step alone. While its bridge status is loading it shows Checking the bridge and Back; a failed status read shows its reason and Retry, without exposing the payee picker. Once the post is claimed, Activity makes the waiting claim with the new token at once. A claim the bridge refused for its token is made again with the next kept token (`claimWithdrawals`), which is taken before it is offered, because the wallet keeps it with that withdrawal from then on, and is given back only when the answer says no withdrawal was given it. That is also how a restored wallet recovers: claiming its post again starts the count from the first token, and each one the bridge refuses as already spent is passed over for the next until one is taken or none is left.

### Lightning withdrawals

When the bridge advertises Lightning support, Withdraw also accepts a BOLT11
invoice pasted or scanned from a receiving Lightning wallet. For an amountless
invoice, enter the amount to receive on Glass's existing keypad; an invoice
naming its amount fixes the pad to it, as a payment request does (one naming
a fraction of a sat is refused, since the bridge pays whole sats). Review the
routing-fee and expiry notice, and slide to withdraw. The bridge sponsors
routing fees up to its configured cap, so the selected amount is both the
Glass balance spent and the exact number of sats received. Expired, invalid
and wrong-network invoices, and ones with under ten minutes of lifetime left,
are refused before spending. Test recipients must use the same Mutinynet
Lightning network as the bridge.

It also accepts a Lightning address (LUD-16), `name@domain` or
`lightning:name@domain`, such as `refund@lnurl.mutinynet.com` on Mutinynet
(`lightningAddress` in `client/src/withdraw.js`). Before the pad opens, the
bridge resolves it through the domain's LNURL-pay service
(`GET /lightning/address/{address}`, [API](../API.md#lightning-addresses);
`resolveLightningAddress`), and one it cannot resolve is refused with the
bridge's reason. The pad's row shows "Lightning · name@domain" and the
amounts both the service (its least and greatest, in whole sats) and the
bridge take, and above the amount the service's description (its
metadata's `text/plain`) shows in full, wrapped and scrolling when long, so
what the slide confirms can be read whole; an amount outside either is refused on the pad. No invoice is
asked for until the slide: the withdrawal then asks the bridge for one of
exactly the chosen amount (`invoiceForLightningAddress`, run in the app's
`sendWithdrawal` before any post token is taken or coin made), checks it
here with the wallet's own invoice check (signature, network, ten minutes of
lifetime), checks that it names exactly that amount, that it comes with the very
metadata shown on the pad when the slide confirmed it (the withdrawal
carries it) and, when it commits to a description by hash, that the hash is
of that metadata (LUD-06), and withdraws to that invoice as to a pasted one.
A service whose details changed since is refused as "Payment details
changed", with nothing spent. If Send is still open, the pad reads the
address again at once and shows the details as they are now: the slide is
disabled until they arrive, and a slide begun before they did is voided
(the control is replaced), so only a slide begun on the new details
confirms them; otherwise Retry opens Send again with
them. Either way the next slide confirms the new details. The bridge's answers are fetched
with `cache: "no-store"`, so no cached single-use invoice is reused. A service or bridge that
cannot be reached, refuses, or answers with another amount or payee shows as
a failed withdrawal with Retry, and nothing is spent. Activity then shows
the withdrawal by its invoice.

The bridge asks the service, not the browser: a browser can read a service
only when its CORS headers are valid, and lnurl.mutinynet.com sends
`Access-Control-Allow-Origin` twice, which every browser rejects. The bridge
sees the invoice anyway when it checks it before the coin is made, so it
learns only the address's name besides; the service sees the bridge, not the
browser. The browser does not take the bridge's word for the invoice: it
checks it as above.

Activity keeps polling pending Lightning payouts across reloads. It shows
Withdrawn to Lightning once the wallet verifies the settlement preimage.
An invoice that expires after the coin is spent remains unpaid and needs
bridge-operator recovery. There is no automatic refund or replacement invoice.
Use an invoice with ample expiry and use it for only one withdrawal. The
optional LND setup and payment recovery
requirements are in [API](../API.md#lightning-payouts). Browser adapter and mounted
UI coverage, Lightning addresses included: `node --test web/client/src/withdraw.test.mjs web/tests/send-flow.test.js`.

## The faucet

The faucet and social sign-in controls live on a separate page. Staging uses
`https://dev-faucet.ideal.group/` with GitHub and X sign-ins. Main currently
keeps automatic welcome coins only: its retry page is `/faucet-page` on the
wallet origin. Request's Faucet contact and Activity's faucet Retry buttons
open the configured page in a new tab, leaving the wallet open. The
`faucet_page` entry in `client/network.json` selects that page; without it the
wallet opens `/faucet-page` on its own origin, as local development does. The
page is a separate build entry (`client/src/faucet-page.jsx`) that loads no
wallet SDK and reads no keyfile. Where it has a host of its own (staging, and
main once social login is enabled) the browser's origin boundary also keeps it
from the wallet's stored keyfile, which matters because a provider sends users
back to that page. On the wallet's own origin (main's welcomes-only mode, and
local development) there is no such boundary: only the page's own code keeps
it away from wallet storage, and no sign-in returns there.

A faucet with a host of its own, apart from `faucet_wallet_origin` (staging,
and main once social login is enabled), shows the same claim form when opened
from a wallet or directly. The Shielded CSV Faucet heading is followed by the
payout amount, when available from status, then the address field and a button
for each sign-in. The amount reflects the first payout or a daily claim
available to this browser. Opened from a wallet, the form is the direct
visitor's with a fresh receiving address
of the wallet's filled in, which the user may change and which none of the
wallet's own faucet asks is paid to, and it claims as a
direct visitor does: the sign-in happens in the faucet tab, with claim keys
the faucet page keeps, and the coins arrive in the wallet as a payment to that
address. What the wallet itself still has to ask for stays a button of its
own, disabled while the wallet is busy: its welcome, and "Claim with … from
your wallet" for tokens it holds from sign-ins made through it.

Direct visitors can paste an amountless payment request from that
network's wallet, then press one
of the buttons under the field, one for each claim method, to sign in with
GitHub or X and claim to that destination. Each sign-in the faucet offers
keeps its button, in the same place and never greyed: it reads "Claim with …"
while a token for today is kept, and "Sign in with …" otherwise. A sign-in
the faucet cannot take just now, with no place left or no campaign running,
is turned away by the faucet, and the page says why. A sign-in stays on offer
after a claim, since
several accounts of one provider may each claim, to the same wallet too: the
faucet's limits are per account. The faucet
rejects requests for a different courier or chain. The receiving wallet can be closed during the claim and
receives the proof through the network's courier. The faucet page uses a
claim-only WASM module and a random claim key for every sign-in, kept in the
browser (`glass_direct_faucet_keys`): token requests come from the key, so
each account gets tokens of its own. An account that signs in a second time
is refused by the faucet, being bound to its first key. The tab keeps the
destination through the OAuth redirect and a first-claim retry. The return
from a sign-in spends its first token only, never a later day's. If that token
was spent already the page says so without reporting a payment, since the
faucet does not say which address it paid. Later claims from a sign-in use
tokens kept in that browser. Each load asks the faucet, in the background
and for at most 15 seconds a key, for tokens of the sign-in it recorded for
each kept key, so one whose tab closed on the way back is still claimable,
also when no places are left. A lookup the faucet did not answer is made again
when the tab is shown or the browser comes back online, and a new signing key
is looked up afresh. A key the faucet has nothing for is dropped once it is an
hour old. Tokens are kept per signing key and claim key, so a late answer for
an old signing key does not replace those saved under the new one. Keep its
site data for the campaign: a provider account enrolled through the wallet,
another browser, or before clearing the current browser's site data remains
bound to its original token requests.

`faucet_wallet_origin` in the faucet page's built network configuration is the
only wallet origin allowed to connect. Main and staging deployments set it
from their own `DEPLOY_HOST`, so each faucet trusts its matching wallet.
Without this setting, only the page's own origin is allowed for local use.
A separately hosted custom wallet must set this field to its exact origin
and rebuild the faucet page. The `wallet` URL fragment cannot grant trust:
rejecting other openers prevents unrelated sites from starting social login
with their own token requests through the trusted faucet page.

The page exchanges presentation state and a fixed set of faucet actions with
the wallet through `postMessage`, checking both the exact window and origin
and a random session identifier. With direct claims on, the connected page receives a
receiving address over this checked channel and claims to it itself, as a
direct visitor does, so only the wallet's welcome and the claims of tokens
it already holds still run in the wallet tab. The full request, seed, keyfile, bearer tokens and wallet identity stay
with the wallet. Without direct claims, all preflight, browser locks, durable
Activity updates, token completion and redemption run in the original
wallet tab. Keep that tab open: closing it disconnects the faucet page, and
Faucet has to be opened again from the wallet. A reload of the wallet tab
(as when a phone discards it in the background during a sign-in) reattaches
to the faucet page still open, because the faucet page keeps posting to the
window that opened it. For that, the wallet tab keeps a record in its own
`sessionStorage` (`glass_faucet_tab`): the wallet scope, the session id, the
pending sign-in's public routing ids (its ask id, attempt and wallet
binding), and the ask id of the sign-in whose result this session already
saved. None of it is secret. After a reload, the first message from the
faucet page's origin carrying that session names the window to reattach to:
the session travels only in the URL fragment of the page the wallet opened,
so origin and session together identify that page. The returned sign-in is
still checked against the wallet's own attempt marker before it is applied.
The faucet page resends a result until the wallet acknowledges it, so if
that acknowledgement is lost and the wallet tab then reloads, the saved id
lets the wallet acknowledge the resent result again without redeeming it a
second time. A sign-in still pending in the other tab is not failed by the
wallet tab's own reload: while the record holds that attempt's sign-in (the
same attempt and wallet binding as the tab's attempt marker), startup leaves
the ask waiting and keeps the marker, so the result can still be taken when
it arrives. Opening Faucet again starts a new session and drops the pending
sign-in from the record; after that a reload with no result ends the ask as
"Sign-in did not finish", and choosing the sign-in again replaces it at once.
Replacing the wallet disconnects the old faucet page and removes its record,
so another wallet cannot reattach to it.
Automatic welcomes on wallet creation and the single automatic welcome retry
remain in the wallet and do not try to open a tab without a user gesture.

A provider button reserves a separate sign-in tab within the tap, then waits
for the wallet's durable ask before navigating it to the faucet's login
endpoint. This tab has no opener. After OAuth it returns to the faucet page
and relays only the public outcome through a same-origin `BroadcastChannel`
to the connected faucet tab, which forwards it to the wallet's saved attempt.
This survives a provider isolating its browsing context and a reload of the
connected faucet page. The callback query remains until the wallet saves and
processes the result; a failed save stays retryable. The wallet answers the
faucet page as soon as the outcome is saved, so the sign-in tab closes then,
and fetching the claim tokens and redeeming the first claim go on in the
wallet tab (the faucet can take up to about two minutes to pay), shown on the
ask. Blocked tabs or missing browser coordination show guidance without
submitting another ask. While a sign-in tab is open, the page's buttons stay
busy; asking anyway says to finish or close that tab first. In the wallet,
"Could not open Faucet" is shown only for a tab the browser blocked; an ask
or returned sign-in that failed shows as "Faucet request failed".

The reserved tab reads "Opening GitHub sign-in…" (or X) until it is navigated,
since it has to open before the wallet has the login address. A sign-in that
went through closes its tab once the wallet has saved the result. One the
faucet turned away keeps its tab open with the reason ("GitHub sign-in did
not go through: …") and says nothing was claimed, because a provider that
has already authorised the app returns in about a second and a tab that
closed by itself would leave nothing to read.

The pane keeps one button for every sign-in the faucet offers and one for the
welcome, and greys out those with nothing to press them for, so what is on
offer does not move about between visits. A sign-in's button reads "Ask with
GitHub" before it is used, "Claim today's GitHub coins" while that sign-in
has coins to claim (each sign-in has its own, so two can be claimed one after
the other), and "GitHub coins claimed today" greyed out once they are. It is
also greyed out, still reading "Ask with GitHub", while the faucet is not
taking sign-ins. The welcome's button is greyed out as "Welcome coins
claimed" once the wallet has been welcomed. A claim names its sign-in to the
wallet (`claims.tokens` says which sign-ins have a first or a day's token,
`claims.covered` which are used); the wallet checks the name against its own
kept tokens before asking. A Claim button's sign-in is used as named, and
only that sign-in's token is redeemed, never another's: one with nothing to
claim (claimed in another tab since the pane was drawn, say) is refused with
a notice ("X has no coins to claim now") and no ask. Only a claim that names
no sign-in takes the default one. The pane leaves out only a refusal that came
back from a sign-in (the faucet's callback outcome, marked `refused` on the
ask): the sign-in's own tab says why, and Activity keeps the row. A claim the
faucet could not pay, or a sign-in that failed some other way (it did not
finish, or the wallet could not go on with it), has no other place, so it is
shown under its sign-in's name with "Not queued:" and the reason, as a
welcome's refusal is under "Welcome".


If `client/network.json` names a `faucet` (the `glass faucet` service, see [the faucet](../docs/wallet.md#faucet)), a new wallet starts at ₿ 0 and is paid ₿ 5 by the faucet as it is made where there is also a [captcha](#captcha) (the welcome). The faucet is a contact, and asking it is an ask like any other (`client/src/faucet.jsx`, with the ask lifecycle in `client/src/use-faucet-asks.js` and reconciliation in `client/src/faucet-asks.js`). In Request's contacts mode it is a row of its own, first while it has something to pay ("Pays ₿ 5 to each new wallet", from the amounts its `/status` states) and last once it has not ("Welcomed yesterday"). Picking it opens the separate page, with no amount pad or message since what it pays is fixed: the amount, one line saying where the ask stands, and, while there is something to ask, Ask Faucet for the welcome and one "Ask with GitHub" button per configured sign-in. Once a welcome has been observed the pane has no button for it: there is nothing more to ask, and no separate button to recover a proof. Ask Faucet already recovers one, since the faucet answers a wallet it has paid by delivering that payment's proof again, which is what a wallet restored elsewhere needs. And a welcome ask the faucet took whose payment has not shown in Activity after three minutes (`STALLED` in `use-faucet-asks.js`) is asked again once by the wallet itself, through the same retry route, keeping its amount (a sign-in's ask is left to its own Retry, since its receiver is its own); the ask that replaces it is marked `auto` and is not asked again by itself. A recovery under way, however it began, offers Retry recovery. What it offers is discovered in the background and rechecked on reconnect or return to the page: sign-ins work without a captcha endpoint, a failed welcome capability check does not hide them, and a transient status failure keeps the sign-ins already known. Welcome availability does not depend on faucet balance or queue capacity, since an already-paid address may need proof recovery even when the faucet is empty.

The faucet pays sign-ins during a campaign of a fixed run of days ([claim tokens](../docs/wallet.md#faucet)), and its `/status` says when (`campaign`). A sign-in pays nothing itself. It is needed once, and the claims that follow need none. Asking with a provider records the ask and sends the faucet the wallet's token requests (`faucet_token_requests`, derived from the seed in the wallet; no address or payment request): one for a first token, good on any day of the campaign, and one for each day left after today. The separate sign-in tab then goes to the provider. Back at the faucet page (`?faucet=issued&provider=`), its public outcome is relayed to the wallet and the ask goes on (`use-faucet-asks.js`): the app fetches the token responses (`POST <faucet>/tokens`), has the wallet complete them into tokens, checking each against the key the faucet published (`faucet_tokens`), keeps them, and redeems the first with the wallet's faucet request (`POST <faucet>/redeem`). The ask then stands as queued, like a welcome the faucet took, until its payment shows in Activity; to the user, signing in gets coins. The pane shows what the claim on offer pays, which is more for a sign-in's first (`first_amount`) than for a later day's (`amount`). On a later day the Faucet's pane names the provider in its claim button (for example, Claim today's GitHub coins). Each enrolled account has a separate daily claim; after one is claimed the button offers the next provider with a token for that day. It redeems that day's token with no sign-in: an ask like the others, made by a button and never by opening the page. A first token the faucet could not pay stays to be claimed the same way, before any day's token. A provider used for this campaign is not offered again (signing in again would get the same tokens), other sign-ins are offered for a further claim, and when nothing is left the pane says to come back tomorrow and the Faucet leaves Request's contacts for the day. Outside the campaign, or when the faucet says today's places are taken (`places: 0`), no sign-in is offered and the pane says the faucet is not taking sign-ins now. A claim the faucet could not pay (empty, busy), or is still paying from an earlier try whose answer was lost (`pending`), fails the ask and keeps its token; one the faucet no longer knows (it started afresh) drops that sign-in's tokens so it is offered again. An account turned away is told why: it is claiming in another wallet (`claimed`), it was made after the faucet's cutoff date (`young&before=`), today's places are taken (`later`), every place is taken (`full`), or no campaign is running (`closed`). A reload while a returned sign-in is collecting its coins is carried on by the app itself on the next load: it fetches the tokens again and takes a claim its first try already made, or is still making, as made. Signing in again from the same wallet gets the same tokens.

The tokens are kept in this browser (`glass_faucet_tokens` in `localStorage`: the wallet's identity, the faucet's issuer name, and for each provider the campaign it signed in for, its unspent tokens, whether the first is spent and the last day claimed; and `glass_faucet_tokens_asked`, the day the faucet was last asked for a provider's tokens), not in the keyfile or its backup. They are bearer tokens for one claim each. A wallet restored in another browser gets them back without signing in, once it is open: once a day at most during the campaign after the faucet has answered (a request that got no answer is made again), for each provider it holds no tokens of, the app sends the faucet the wallet's token requests for every published key, which the faucet answers if they are a sign-in on record. That request, like the sign-in's, lets the faucet tie the browser's network address to the account's record; redemptions cannot be tied to either except by timing, and the first one follows its sign-in at once.

The ask is on record. Making a wallet still asks by itself where faucet submission is supported, and writes an Asked Faucet row in Activity (an entry of `glass_requests`, marked `faucet`, for each outstanding receiving request): Asking while submission is active, Queued once admitted, and Not queued with the reason when refused. The app distinguishes a welcome from a sign-in claim and uses the faucet's admission status and target coin identities to reconcile it. A `new` response overrides any browser guess that an old claim or earlier attempt made the ask a recovery.

An admitted ask stays retryable in Activity and Request once submission finishes, including after a reload. The faucet's unpaid welcome queue is in memory and may disappear on restart or a failed payout, so Queued is an acknowledgement rather than a guarantee of payment. After three minutes without the payment (or once the wallet has spent its own retry) the row reads No payment yet and, like the pane, says the payment has not arrived (`faucetAskStalled` in `client/src/faucet-asks.js`). Retry welcome checks the same saved request through the challenged retry route; a queued sign-in lets the user choose a provider again, reusing that provider's unpaid logical request and its original payment baseline. Each OAuth redirect still gets a new attempt ID; choosing another provider keeps its request separate. The previous payment may still arrive. Retrying neither marks the previous ask refused nor requires deleting its row, and the shared submission lock continues to prevent concurrent requests across tabs.

A dedicated Web Lock covers the actual preflight and HTTP submission across tabs. Another tab probes that lock, so it does not label a live welcome interrupted or replace its ask with another submission. The lock releases when submission ends or the page closes. If the Web Locks API is absent or incomplete, faucet submission is unavailable: the app shows guidance to use HTTPS and an up-to-date browser, hides Ask, Retry and Restart actions, and rejects attempts before preflight, saving an ask or making an HTTP request. Existing proof receipt and reconciliation still run. An unanswered sign-in can still be open at its provider after a supported submission releases the lock. The app does not call such a sign-in failed. When no submission is active it says the sign-in didn't finish and that asking again continues it, with the same Ask with button (there is no separate restart), including on returns through a typed address, bookmark, new tab or mobile handoff. An interrupted welcome offers Retry for the same saved request through the challenged `/welcome-retry` route. Neither action requires deleting the Activity row first.

Faucet asks use the same wallet-scoped, serialized metadata transactions as contact requests. Submission and OAuth navigation wait for the durable row write; admission and return callbacks wait for their own saves. Each operation captures the wallet, network and replacement generation, so a late reply cannot mutate a replacement wallet or start a sign-in for it. A successful welcome saves its wallet-scoped marker before removing the ask; a failed save leaves the row available for retry. Ordinary request-payment reconciliation skips faucet rows and history trimming retains them until their explicit settlement or removal.

The welcome marker is `{ address, created }` under the wallet-scoped `glass_faucet_welcome` key. It is saved under the wallet lock before removing a settled ask, retains the existing time only for the same faucet address, and hydrates across tabs and reloads. The global `glass_contacts` map keeps contact labels; its edits, deletions and stale-tab writes cannot alter welcome provenance. Legacy `welcomed` annotations in that contact map are not authoritative. Wallet replacement clears the owned marker with the other retired metadata, and network scopes keep their markers separate. This changes browser UI metadata only, without changing a keyfile or payment encoding. If the initial faucet-address lookup fails, a successful explicit ask refreshes the active address, contact label and welcome display without a reload; wallet-binding checks still reject stale lookups.

Before opening sign-in, the wallet also saves the public ask, its attempt ID and its wallet/network/generation scope in that tab's `sessionStorage`. The wallet's own tab never goes to a provider: a sign-in always opens in the faucet page's tab, and a provider ask that comes without the faucet page's navigation is refused ("Open Faucet to sign in.") before anything is written. A relayed callback (`?faucet=<outcome>` on the faucet page's callback tab) updates only that attempt in the matching scope, and is refused when this tab's marker names another attempt or wallet. Its public query remains in the callback tab until the Activity update succeeds, and the faucet page sends it again until then, so a failed storage write can be retried without another sign-in or request. Successful handling removes only the callback parameters and preserves unrelated URL state. The wallet also holds an outcome it could not save: before starting a replacement attempt, the app first saves it through the same return processor. If that write fails, it keeps the outcome and marker and stops the replacement; if the callback saves but the replacement row does not, the original row already records its correct result. The initial session marker is read once per mount rather than on each render. If its row was removed, the saved public ask restores a row for the outcome; if another ask has since taken its receiving address, the outcome is shown as a notice instead. Opening another wallet tab does not itself fail an OAuth flow still running elsewhere. Errors before the ask can be written remain visible in Activity and the picked Faucet pane. The wallet tab can still leave by its own links (Explorer, say); restored from the browser's back-forward cache it runs none of its startup, so it applies the same marker rules then as on a reload, and tries again to save an outcome it still holds, showing a callback-save error if that fails. A callback-save error also remains visible when another tab denies a new ask the submission lock. Only a new operation already saving that same outcome suppresses the older save error; a lock-contention notice cannot replace it.

Each ask snapshots the wallet's full SDK history after opening, rather than the visible Activity cache. Activity caching remains limited to rendering. Settlement waits for a wallet-bound full SDK snapshot for asks that can still settle, including failed isolated sign-ins whose delayed payment may arrive. Ambiguous legacy provider asks without exact recovery targets do not trigger snapshots. That snapshot refreshes on receipt, incoming-mail, balance and wallet-reload events even when Activity's latest twenty rows do not change. Publication and backup events do not trigger that history refresh. Failed snapshot reads show a payment-check error and retry on focus or reconnect even when Activity is unchanged; success clears only that read's error. Background history failures preserve an existing faucet error, including a failed OAuth-result save. Dismissing a history error keeps the unchanged failure dismissed across wallet events and return retries, while a different failure can still appear. A successful snapshot, wallet replacement, or removal of the last settleable ask clears that dismissal. Coins keep their identity through preconfirmation and receipt, so an earlier payment already in SDK history cannot answer a later ask when Activity loads or changes rows. A new incoming payment settles an ordinary welcome ask; a sign-in payment settles its claim without marking the wallet welcomed. `redelivering` schedules recovery, not recipient credit. Its optional `payment_coins` lists every exact payout already made to the address; recovery waits until **all** those coin identities are credited. Already-held proofs count, but a completed daily claim cannot substitute for a different missing welcome proof. Successfully settling a welcome recovery records `welcomed` and preserves any existing welcome time. Legacy acceptances without a status or target identities, and `pending` replies without a target list, are acknowledged as accepted requests rather than left permanently pending; that acknowledgement does not confirm coin receipt.

Target lists include all payout kinds at that address and do not prove their purpose. A known empty list differs from omitted or malformed metadata. The server omits sets above 10,000 coins rather than returning a partial set, and the proxy and client validate the full list. Without current target identities the app cannot track recovery completion: it clears the pending ask and shows a non-crediting notice that proof redelivery was requested but the faucet did not identify its coins. It does not mark the wallet welcomed or create a received transfer. A saved recovery row without targets is acknowledged on load without another request or captcha. Acknowledgement notices preserve unrelated errors, including unsaved OAuth results. A failed acknowledgement save retains its row and reports its own error; a successful retry replaces only that error with the acknowledgement. Amount-backfill failures belong to the affected ask: saving its amount or removing its row clears the warning. Acknowledging that same recovery may replace its amount-save warning, while errors for other work remain visible. An old cached target set cannot prove that no additional payouts now exist, so neither that cache nor an arbitrary received faucet coin establishes completion. Older saved asks can still share an address. If several can own a payment, ordinary matching waits for exact recovery targets rather than guessing from amount or arrival order; all recovered identities are excluded from the other same-address asks. That ambiguity survives acknowledgements and removals; an older provider marker restored without its row is likewise treated conservatively unless it records an isolated receiving address. When an ambiguous accepted welcome observes a newly credited coin, the app reads `POST /welcome-status` beside the configured captcha endpoint (preserving its API origin and path prefix) for the sender's exact target list and settles only when every target is held. Every public lookup requires a single-use ALTCHA challenge solved by the existing worker, with no free reads. Signed challenge data binds the request, and a separate HMAC domain keeps admission proofs separate. Invalid, expired or replayed proofs reveal no targets and never reach the private listener; bounded replay tracking refuses lookups when full rather than forgetting live proofs. A client IP can redeem at most 100 lookup proofs per rolling ten minutes across all requested addresses, preventing one client from exhausting the shared 10,000-entry cache; exhaustion returns 429 with a retry interval. The shipped services explicitly trust the loopback Caddy proxy's last forwarded client address; direct deployments ignore forwarded headers by default (see [HTTP API](../API.md)). This adds work per lookup rather than verifying wallet ownership: a holder of the address can still read its targets after solving the challenge. Inspection neither admits a payment nor requests redelivery and spends no free creation. The read is deduplicated by observed coin identities; a failed lookup can retry on reconnect or focus. Dismissing it keeps the same ask's unchanged error dismissed across retries; a different error remains visible, and success clears the dismissal. Inspection failures preserve an unrelated existing faucet error, including an unsaved OAuth-result warning; inspection recovery cannot clear that unrelated error. Newer inspections supersede older replies and queued writes, including retries for the same evidence, so stale responses cannot shrink target lists or replace newer results with old errors. Success clears that ask's earlier inspection failure even when its coin evidence changed, while preserving unrelated notices. Missing, malformed or oversized target metadata keeps the row and its ambiguity instead of guessing receipt. A target-save failure retries the durable write using the already read identities. These optional browser metadata fields change no signed or keyfile format. The faucet itself deduplicates all payout kinds to an address, including historical claims, so recovering an old shared address does not promise a separate welcome payout. Acceptance never promises new coins, proof delivery or replenishment of spent coins. The read-only target route can reconcile an existing payout but cannot confirm an unpaid queue still exists; re-admission after a restart still requires an explicit challenged ask. Activity's foot remains Hold for backup and Explorer.

Welcome and recovery keep one request in this browser (`faucetRequest()`, `glass_faucet_request`), made afresh when the saved address belongs to another wallet. Each provider keeps one unpaid claim request (`faucetRequest({ provider })`), separate from the welcome and other providers, under `glass_faucet_claim_request:<provider>`. Reads, ownership/network checks, issuance and cache writes run under the wallet lock. Retries reuse that logical request, its creation time and baseline while rotating the OAuth attempt ID. Existing isolated Activity requests can seed the cache after upgrade, and a failed Activity write does not lose the saved receiver. A successful SDK issuance whose cache write fails is retained for the next write attempt in that tab. Once SDK history or a preconfirmation shows a payment to that receiver, it is retired and the next logical claim gets a fresh address, so an additional late payout cannot settle the replacement. Removing an unpaid Activity row does not burn another address on retry. Issuance still uses ordinary SDK requests without changing signed or keyfile formats. Every faucet request names this network's courier regardless of the courier chosen elsewhere; the wallet always pulls from it. Pending welcomes and earlier sign-ins retain their own Activity rows, and reconciliation checks every retained ask. Request shows each retained welcome and sign-in status independently, and each action follows its own ask: a newer failed claim cannot hide a queued welcome or change Retry welcome to Ask Faucet. Discovery, request validation and provider button labels share `client/src/faucet-providers.js`. A welcome arriving after a cancelled sign-in settles its own row and records its welcome, while the failed sign-in remains retryable; the opposite arrival order is equally unambiguous. The canonical welcome address stays in Send's contacts as Faucet. Separate sign-in addresses keep marked Faucet labels in `glass_contacts` while they have an outstanding ask or appear in the current twenty-transfer Activity view, and stay hidden from Send's contacts. Generated labels outside that set are pruned once per successful history snapshot for the current wallet and generation, preserving asks present when the read began so settlement cannot drop a label before Activity refreshes; edited contacts remain under user control. The faucet's payments therefore read Announced from Faucet, then Received from Faucet, by the address it pays, which only the faucet was given (and the wallet server and courier saw). Without a `faucet`, as in the local `network.json`, a new wallet is minted ₿ 5 in the browser instead (`client/src/demo.js`: unbacked demo issuance; past a few a day from one address, only after a [captcha](#captcha) where it is on), and the prerendered new wallet (`build.mjs`) shows whichever starting balance applies.

## Contacts

Contacts are the wallet's own (`docs/wallet.md`, [Contacts and authenticated messages](../docs/wallet.md#contacts-and-authenticated-messages)): they, their cards and the requests sent them are in the keyfile and its backup, so they come back with a restore and are shared by every tab. The app keeps nothing of them in this browser except `glass_payees` (below); what older builds kept (`glass_contacts`, `glass_contact_card`, `glass_requested`, `glass_dismissed`) is not read or migrated, and is removed when the wallet's metadata is cleaned up.

**My card.** My card, above the tab bar on Request's contacts mode and on Send's first step, opens a modal with this wallet's public card (`public_card`): its QR, and Copy (Share on a phone). Anyone who has it can add this wallet as a contact; a person's card is a payment request for any amount, so a QR scanner or paste reads it as such. New card (a second tap confirms) moves the public card to a fresh address (`rotate_public_card`), and cards handed out before take no more introductions; contacts already made are unaffected.

**Adding a contact.** Add contact takes a name and a card, pasted (a `scsv:` or `web+scsv:` link or a `#pay=` link reads as its card) or scanned with Scan, and records the owner as a contact (`add_contact`): nothing is sent, and the owner learns nothing until this wallet asks them for a payment. The contact is listed at once ("Added") and can be paid and asked like any other (it is `pending` until it accepts, which asking lets it do). A name another contact has is refused, and text that is not a request is "Not a contact card". Pasting a card into Request's field opens the same form. An introduction someone else sent (found by a courier pull, `introductions`) is listed first in the contacts. Without a request it reads "Wants to be your contact" with the start and end of its address: its page asks for a name and has Accept (`accept_introduction`, which sends them a card of their own) and Dismiss (`dismiss_introduction`). One that carries a request (the wallet that asked a contact it had only added, below) reads "Someone sent you a request · ₿N", with the request's message and the start and end of the card's address, and "Someone sent you N requests" when several came from one card. Its page names the card, its request and message, notes that accepting trusts that card (the request is authenticated under the card's key, so it comes from whoever holds the card, which says nothing of who that is), and has Accept and pay (accepts under the name given and opens Send with the first request, which then pays as any request from a contact), Add contact (accepts only: the requests are then listed in Activity as requests from the new contact, to pay or dismiss later) and Dismiss (deletes the introduction and its requests).

**A contact's page.** The pen on a contact's row opens its page: its name (Save renames, `rename_contact`), whether it is pending or when it was last heard from, the courier this wallet's cards for it name (Same as mine, or any known courier: `set_contacts_courier` for that contact), and the requests sent it, each with Cancel (`cancel_contact_request`; not offered while the contact is pending, since a request sent then travelled in an introduction that cannot be withdrawn, and it can be cancelled once they accept).

**Requests to contacts.** Ask Alice, on the pad a contact's row opens in Request's contacts mode, makes a request for the amount and message typed (none asks any amount) and sends it to that contact (`send_contact_request`): signed on a fresh address and posted authenticated to the contact's card, or, for a contact that has not accepted, in an introduction posted to its public card with this wallet's card for it, which it can accept and pay or only add. Asking spends nothing, so it is a button, not a slide. The request stays with the contact, listed on its page and counted on its row ("1 request sent"), until it is cancelled there; the wallet, not the browser, keeps it, so a failed send shows the courier's reason and leaves nothing behind. The contact's wallet finds it in its courier pull (`requests()`) and Activity shows it among the transfers as "Alice requests ₿ 7" with its message: the name is the contact whose card key authenticated it, so a request is named by who sent it, and the start and end of its address stand in only if that contact is gone. A tap or Pay opens Send with it; the row reads Paid once this wallet has paid its address, and its bin dismisses it (`dismiss_request`: the courier's copy is deleted and a later post of it is ignored). Paying a request settles it in the wallet the same way. Requests are listed only while unsettled, so none is kept in this browser.

**Paying a contact.** The contacts on Send's first step are rows in Activity's frame, the same rows Request uses: a tap reads the contact's card as a payee (a pending contact too: paying needs no acceptance, and goes anonymously). A payment is anonymous unless the payer opts in: where the payee is a confirmed contact's card or a request that contact sent, the pad has Tell Alice it was me (off by default, kept per payment among several), which makes the handoff authenticated under this wallet's card for them (`tell_sender`), so their Activity can name this wallet as the payer. Pay again, in the popover of a sent payment's label (with Sigil), pays the contact's card again. Activity names a payment's payee by the contact whose card or sent request holds its address, or, once the request it paid is gone, by `glass_payees`: `{ address: contact id }`, the newest 200, wallet-scoped (see Storage), written when a payment to a contact goes out. With a faucet, the addresses it pays are labelled Faucet the same way (see [The faucet](#the-faucet)); the Faucet is a row of Request's contacts, not a contact of the wallet. A payment received is labelled by the contact whose card or request addresses it, and otherwise plainly; the app does not record who a received payment came from.

**Sharing my card with payments.** On the pad, a payee that is no contact (or one that has not accepted yet) offers Share my card with payments, a switch for a wallet setting (`share_card`, `set_share_card`; off by default, in the keyfile, so it applies to every payment until turned off). With it on, the payment's handoff carries a card of this wallet's for the payee, authenticated under that card's key, which the payee's wallet keeps with the received transfer (`payer_card` on a transfer). Activity then shows Add as contact on that Received row, which opens the add form with the card in place and a name to give: the payer is added like any contact, and asking them reaches them as an introduction with the request. The card says the payer holds its key, not who they are.

Anyone with one of this wallet's addresses can still post to its mailbox: a request that no contact's key authenticated is not listed, and the names shown are the user's own notes.

## Storage

If saving a request’s payment status fails because browser storage is full or inaccessible, the wallet stays open and Activity shows Request history not saved with Retry saving. Payments observed during the failure stay in memory for that retry, even if they leave the wallet’s latest history page. Once storage works again, saving updates the request status without counting a transfer twice. Removing a request that cannot be saved leaves its row in place and reports the error with Retry removing.

Wallet-owned UI metadata (queued payments, asked requests, payee labels, the shown request and faucet welcome provenance) is stored under `glass_wallet_metadata:v1:` keys scoped to the network and the wallet’s public identity. The network is named by its chain and its protocol network identity, which the wasm wallet derives from `network.json` (`GlassWallet.network_id`). The SDK selects that namespace before wallet callbacks run. Initial WASM loading preserves typed Request and Send drafts; early Show QR actions wait for the active namespace before issuing an address. A real wallet replacement resets those drafts. Replacing a wallet selects a different namespace rather than trying to reuse keys after deletion; late operations bound to the old identity cannot update the new wallet. Opening or reloading the same wallet preserves its metadata.

A per-network registry records the active public identity, a generation, and identities awaiting deletion. The registry must exist before the app saves wallet-owned metadata. A replacement records its new identity and pending deletions before removing any old payloads. If that write fails, the previous active identity remains in the durable record: opening the replacement wallet after a reload can still finish the transition and delete all old wallet-owned values. A returning identity cannot read or write its metadata until its pending cleanup is complete. Unregistered saved namespaces remain untouched.

The network identity covers the consensus settings, the DA marker and the pinned keys the ledger depends on. Two networks served from one origin that differ in any of them, such as the DA marker, therefore keep separate registries, and opening a wallet on one never retires the other’s entries. Under L1 sequencing the validator key is not part of the identity, so a rotated validator key leaves saved metadata where it was. The chain is not part of the identity either, but payment requests are written for one chain, so it is part of the scope.

Earlier builds scoped the metadata by the raw `network.json` fields: chain, publisher key, validator key and sequencing. Every activation looks there for entries of the wallet it activates and moves them (`adoptFormer`, `finishMove` and `formerNetworkScopes` in `client/src/wallet-metadata.js`):

- It looks under every spelling of the current settings and takes only registries the active wallet owns. The raw fields left the DA marker out, so a registry of another wallet may belong to another network; it stays untouched, and usable by a tab of an earlier build, until its own wallet opens. That wallet’s entries are then taken even if another wallet opened on this network first. Deletions owed under the new scope run before a move is recorded or finished: they need no room and may free what the move needs. A wallet still awaiting deletion there waits until that deletion is done.
- The new registry is saved first, listing the scopes to move from. That list is the record of an unfinished move. It is written before an old scope is touched and kept under the new scope, so a later `network.json` that no longer names an old scope, after an L1 validator rotation for instance, cannot lose track of it. If it cannot be saved, the old scope is left as it was and the next activation tries again. No metadata is read or written while the list is there.
- Deletions a listed scope still owed are finished next, so entries awaiting removal are not brought back. The migration also deletes obsolete browser contact data from that scope. The wallet now keeps contacts and contact cards in its keyfile and backup.
- The scope’s registry is then replaced by a marker, which is kept for good. A tab still running an earlier build cannot read the marker as a registry: its metadata reads and writes fail with “Saved wallet metadata registry could not be read” until it is reloaded, and its request actions stop before sending. It can therefore neither save entries where the current build no longer looks nor change entries while they move.
- The entries then move one key at a time, so the store never needs room for all of them twice, and the registry is saved again without the list. A value too large to be held twice is removed from the old scope before it is written to the new one and put back if that write fails. That value is lost if the tab is killed between those two calls, or if both the second write and the write back fail.
- A value the new scope already holds is kept. When two spellings hold entries of the wallet, each key is therefore taken from the spelling the current settings use, and otherwise from another, so nothing kept under only one is lost.
- Any activation finishes an unfinished move it finds, from the values already moved, whichever wallet is opening. If that is another wallet, the moved wallet is then retired like any previous owner and its entries are deleted, so restoring it later does not bring a half-moved entry back.
- A spelling that holds no registry gets the marker on every activation, so a tab of an earlier build cannot start one there. If that write fails and such a tab starts a registry before the next activation, that activation takes it like any other; for a key the new scope already holds, the old tab’s value is dropped. If the wallet is replaced first, the registry and its entries are deleted with the wallet’s other entries, along with any deletions that registry still owed, so restoring the wallet does not bring them back.
- A move changes the saved values without changing the owner or generation, so the moving tab’s listeners are told and reread them; other tabs see the storage events. Bindings stay valid, so the action whose activation made the move still applies.
- An old-scope registry whose content cannot be read as a registry is left as it is. It is not taken, and it does not hold up a move, a deletion or a returning wallet.

The move needs room for the marker and the list, a few hundred bytes. A store without that leaves the metadata unavailable until space is freed; the next activation then carries on.

Entries saved under an L1 validator key that was rotated away before that first activation are not found, since the old key is no longer in `network.json`.

Activation, cleanup and metadata mutations run under the SDK’s wallet lock using the latest stored wallet. Each mutation validates its captured identity and generation after acquiring the lock, then reads, merges and writes synchronously; another tab cannot replace the wallet between validation and the write. Request actions await that durable write before contacting the courier. Ordinary SDK calls retry a failed metadata activation even when the keyfile has not changed. Each bound metadata read or write checks the shared owner and generation, rejecting callbacks that finish after another tab has completed a replacement. A tab refreshes its forms when the shared generation changes, including when another tab restored the same identity. A tab blocked on cleanup resumes when the shared pending entry is gone. Changing a metadata binding during recovery preserves that wallet’s pending payment observations; replacing the wallet clears them.

List updates read that namespace before applying changes, so an empty screen caused by a read failure never replaces an existing saved list. Queue, Remove and Dismiss update the screen immediately while their writes wait behind wallet traffic. Pending local changes are applied over refreshed saved lists, so another tab’s storage event cannot undo a tap. A failed save rolls back that local change and offers Retry; retry rereads the same wallet’s saved data before merging the change. Successfully removing a pending queued addition, including through Retry saving, prevents its earlier addition retry from restoring the row. Successful reads restore missing outgoing request rows even when reconciliation has no changes to save. Metadata save errors have their own dismissible banners and retries, so a background refresh cannot hide a failed payment’s Queue offer or another unsaved action. Repeated failures of the same action share one retry; dismissals and queued additions are idempotent, so repeated retries do not duplicate them. Once a queued payment is made, its row is hidden and cannot be resent for the current page’s wallet session, even if deleting the saved row fails or a storage event reloads the stale list. Retry saving only retries deletion. This suppression is in memory: reloading or opening another tab before deletion succeeds can still show the saved row. A dismissed background error stays hidden until storage succeeds, after which a new failure is reported. Received-request refreshes and request-payment reconciliation read durable storage to recover missed hydration and other-tab changes, without taking the wallet lock when there is nothing to write. If the request-history preflight read fails, it enters the SDK lock to retry activation; Retry saving can therefore restore the binding without waiting for a background refresh. Actual writes reread and merge under the lock. Unchanged content retains its React state reference instead of redrawing Activity.

Older flat keys have no trustworthy owner and are never imported into a wallet namespace. They are obsolete UI metadata only: the wallet keyfile, coins, proofs and pending signed payments are unchanged. Old flat request history, queues and contact cards therefore do not appear after this storage-format change. Cleanup removes those obsolete flat keys and explicitly retired namespaces without reading their payloads; Retry clearing attempts the remaining work. A recovered store can complete cleanup even if the old values were unreadable, and cleanup cannot delete the new wallet’s metadata.

**What the stored-wallet checks guarantee.** With tabs running this build, the browser shows or hands out a receiving address (a request, its QR, the public card) only after verifying that the keyfile stored now contains it. Containing it matters: an older file of the same wallet has the same identity and lacks the addresses issued since. If that check fails, the address is withheld. When the app observes a change of wallet, it hides the address on show until it has verified it again (a wallet call that sees the change and then fails to take it in, as where this tab's storage cannot be written, tells the app all the same, and so does one that cannot read the stored copies at all, or a view's own check that cannot; once per run of failures, since the app's refresh follows the event); a check that reads the stored wallet for one view, and finds the wallet replaced (another wallet's keyfile, none, or a file lacking an address held by the keyfile the last check read or by the one the open wallet was loaded from), tells the app too, once while that keyfile stays the one read and the open wallet's does not change, so every other view checks again and none goes on showing an address of the wallet from before; these notices, and those for a wallet call that finds the keyfile last checked no longer stored (or the store back at the open wallet's own keyfile, lacking an address a check has read since) and for another tab's `localStorage` change (of the keyfile, or a clear of the whole store), are given whether or not this tab still has a wallet open, since a tab that released its wallet can show an address again once the wallet is restored; it cannot take back a copy someone already made, so an address copied or scanned just before another tab replaced the wallet is outside the guarantee. The same holds for a request posted to someone who pays it: the faucet's requests are checked under the wallet lock immediately before the post is made, and a wallet replaced between that check and the post is in the same position as one replaced just after it. The keyfile checked is also in the copy shared between tabs before a request is given to the faucet or paid to by a gift: where a wallet call cannot write it there, the call fails with "Could not save the wallet. Try again." and nothing is handed out. Copy and Share, on Request and on the public card, ask the stored wallet at the press: the copy or the share is started under the wallet's lock, and only if the keyfile stored then holds the address (`handOutRequest`), so it does not rest on this tab having heard of a change, and no restore lands between the check and the start; where the address is gone or the check fails (at any point of the call, taking the lock and reading the stored copies included) nothing is handed out, and the views check again. A copy's second try, after the clipboard refused the first, goes through the same check again, and a press that waited for the lock is dropped if its view has closed or has shown something else meanwhile (the contacts in place of the code). The QR on screen has no press to check at, and rests on the notices above. Copy and Share also check, as they are pressed, that no change of wallet has been heard since their address was verified, so a press that lands between the wallet's event and the screen's update hands out nothing. A copy to the clipboard whose first try fails is tried a second time only if the request is still the one on offer, its view is still open, and no change of wallet has been heard since. A restore decides that it may replace what is stored only after reading it: a keyfile entry that cannot be read is not taken for none. A wallet is taken as the user's (by Create, a gift link or an unlock) only once a keyfile of it is in the copy shared between tabs, written in the transaction that clears its unused mark (or, for a wallet made while the store took no writes and so never marked, by the take itself): a tab whose `localStorage` has not yet heard of the wallet finds it there, and its restore does not replace it. Where the shared store does not keep the keyfile, the take fails with "Could not save the wallet. Try again." The guarantee covers ordinary concurrent use, two tabs acting at once included, with one failure at a time (a storage read or write that fails, a tab closed mid-call). Cases that need a tab on an earlier build together with a failure, or two independent failures, are described below where they are known and are not otherwise defended against.

The keyfile is the whole wallet, kept unencrypted in `localStorage` by the wasm wallet (see [the wallet lifecycle](../docs/wallet.md)); clearing the site's data loses it, and the words then restore it from the courier backup. Any number of tabs can have the wallet open (in a browser with Web Locks and IndexedDB, as every current one has). Each call into the wallet holds a Web Lock, and starts from the keyfile the last call in any tab saved: that keyfile is kept in IndexedDB too (`glass-wallet`) with a count of saves, also kept in `localStorage`, since one tab can read another's `localStorage` write late; a tab that finds a newer one opens the wallet again from it first, and a keyfile saved by a call whose tab closed before sharing it counts as the newest. A call does not run at all while that shared copy cannot be read: the read, and the opening of the store, are tried three times, and then the call fails with "Could not read the saved wallet. Try again." (`WalletUnreconciled`), with nothing signed, published, saved or handed out from this tab's copy, which may be older than the one there or a wallet another tab has replaced; a stored wallet does not open, and is not judged to be another network's, until the copy is read. Before the SDK runs, the adapter ensures the local save count is at least as high as the shared revision it is using. If that update fails, the app asks the user to free browser storage before retrying. Once a wallet turn starts, a later save-count or IndexedDB write failure leaves its saved local keyfile eligible for reconciliation. Only a browser with no IndexedDB at all has no shared copy, and works from its `localStorage` alone; one whose IndexedDB is there and never opens, or whose access to it throws, cannot use the wallet until it does: a store that could not be reached once is tried again at each use, not taken for absent. So no tab signs from, or saves over, a state another tab has moved on from, and every tab's Activity follows. Taking the latest keyfile is right for tabs on one wallet, but it would also take a different wallet stored meanwhile, so a payment, a batch or a gift notes the wallet's identity as it is asked for and is refused under the lock if another wallet is there by then (`walletActedOn` in `client/src/wallet-driver.js`). The identity is the one noted when the wallet was installed, since the wallet itself cannot be asked while another call holds it. Nothing is paid, and the page, by then showing the other wallet, says nothing of a payment or batch it did not ask for; a gift's screen shows "This wallet was replaced". A wallet in use cannot be replaced from another tab, so this only arises where a restore in one tab lands in the instant after Create is pressed in another, before the wallet made there is marked as taken. The tabs on screen run the background cycle, and a hidden one only when no tab has run it for a while (`glass_cycled_at`), so a hidden tab's slowed timers do not hold payments up. (A lock held for as long as a tab is open would pick one too, but WebKit then never finishes reloading that tab.) The requests, queued payments and names the app keeps in `localStorage` follow other tabs' changes too. When a stored wallet cannot be opened (the network, say), the app stays on it with the reason and Retry rather than going to the login, and a new wallet is never made over a stored one: only a saved wallet file replaces it. A keyfile in a format this app cannot read (an older one) holds nothing it can spend, so that one goes to the login, where Create or a saved file replaces it. A keyfile made on another network, such as a wallet saved before the deployment changed its DA marker, reads but never opens here (`Error::OtherNetwork`), so Retry would only fail again. The app asks the keyfile itself (`GlassWallet.stored_on_other_network`), not the error text, and that says so only under settings a network can run: with a key missing or the windows out of bounds (`max_anchor_age = 0`, say) the wallet does not open either, but the settings are what is wrong, the wallet opens again once they are corrected, and it is not offered for removal. The app then shows "This wallet is from before a restart" — the network was restarted, so its coins can't be used here — with two actions instead of Retry: "Save previous wallet" shares or downloads the stored keyfile as `shielded-csv-wallet-previous-network-<date>.wallet` without opening it (`GlassWallet.previous_network_keyfile`, the same bytes Save wallet file gives, decoded from the one reading of the stored entry that is also checked and recorded as the saved revision, since another tab can write between two readings), which restores the wallet wherever that network still runs; "Start new wallet" asks for a second tap ("Remove it and start new", warning that without the saved file or its words the wallet can't be recovered), then, under the wallet lock and only if the stored keyfile is still another network's (another tab may have replaced it) and is exactly the revision the user saved (a file counts as saved once it is shared or its download starts, not when the share sheet is closed), or with no file saved the one stored when the warning was shown (`client/src/previous-network.js`: a tab still on the old build can save a newer one, with pending signed payments, in between, and then the app asks for it to be saved again, however often removal is asked for; the copy shared between tabs in IndexedDB has to be read and to be that same keyfile, so a removal that cannot verify the latest revision removes nothing), deletes it, its shared IndexedDB copy, the unused mark and this tab's issued requests, and loads the page again, so nothing of the failed open stays on screen: the login (or a gift link's landing) as on a first visit, with a wallet made ahead where Create does not wait for the server. In a browser without IndexedDB there is no shared copy to read or delete, and the keyfile alone goes. Elsewhere the removal is recorded beside the shared copy first (`removals`: for each wallet removed, by its identity, the count of its last save; a later removal of another wallet keeps the first's), and stays: a tab whose `localStorage` has not yet heard of the removal still reads the keyfile, finds none shared, and would share its own back as the only copy, bringing the wallet back for every tab. Finding the record to name the wallet its keyfile is, at or after that keyfile's count, its next call removes the keyfile there instead, whatever network that tab runs: one still on the wallet's own network knows the keyfile for a wallet of its own, and stops using it. No other wallet is taken for the one removed, and the removal leaves this browser's count one past the record, so neither is a keyfile saved since, even that wallet's again from its file, should the tab that saved it close before counting the save. A tab still running the build from before these records ignores them, and shares the wallet it holds open back on its next call, at a count past the record. So a record stands until the user restores that wallet here: a keyfile it names is removed again, from both copies, by any tab's next call and by every check of the stored wallet, however far past the record its count is and whichever network the tab runs, its own included. The removed wallet stays removed for as long as such a tab is open. Restoring from a file or words (`restoreKeyfile`, `restoreWords`) stages the restored keyfile first: it is checked and handed back as text without being stored (`GlassWallet.checked_keyfile`, `restored_keyfile`). Under the wallet lock it is then committed with its removal record update and the replaced wallet's unused mark in one IndexedDB transaction (`commitRestore`), and only after that commit does it replace the keyfile in `localStorage`. If it does not commit, the restore fails ("Nothing was restored") with the stored keyfile never touched, so there is nothing to undo, the record and the keyfile shared never disagree, no tab removes a wallet the user was told was restored, and none shares a removed one back over it. If it commits and this tab's `localStorage` then has no room for it, the restore stands: the app says the wallet was restored and to free space, and the tab takes it from the shared copy at its next call. The app activates the restored wallet's metadata after the commit. The staged keyfile belongs to the one wallet call that staged it: it is taken and cleared before anything in that call's cleanup can fail, and a later call never commits it. Where the restore replaces the unused wallet made ahead, the same transaction records that wallet as removed, at the restore's count: a tab that saved a newer revision of it and could not share it would otherwise find its copy level with the restore, and a tie between different keyfiles favours the local one. One case is known and left: a tab that saved a newer revision of a wallet and could not share it, before that wallet was removed and then restored here from an older file, still holds that revision at a higher count of saves, with no record left to name it once the restore has forgotten the removal. Its next call shares it over the restored keyfile. It takes a save that failed to share, a removal and a restore of the same wallet, in that order, and a tab that made no call in between (one that did has its copy's count on the record, and the restore is counted past it). Words typed at the login are matched against the keyfile the wallet lock has reconciled, in the same call that opens and takes that wallet: matched against this tab's copy from before, they could be those of a wallet another tab has replaced, and the wallet restored there would open as if unlocked by them. Where that keyfile does not parse, words typed go to the backup restore. The committed IndexedDB revision also lets a tab recover when updating its local sequence fails. A check of the stored wallet reads the shared keyfile and the removal records in one IndexedDB transaction, as a restore writes them in one, so a check racing a restore sees both from before it or both from after. A removed keyfile is excluded before choosing the newest usable copy, so an eligible shared wallet can still open when the local copy was removed. A copy rejected as removed raises the count of saves past its own, in this tab and in the record, and the restore is counted past the record and the latest copy, so a tab still holding the rejected copy takes the restore for the newer. A tab that has the removed wallet open releases it at its next call, whether that call finds the removal on record or its `localStorage` already shows the keyfile gone, and Create in a tab still holding a stale copy of it makes the new wallet once that copy is cleared. Create, the words and a saved file then work as in a fresh browser; per-wallet UI metadata follows the new wallet's identity as for any replacement. Nothing else removes such a wallet: Create, a gift link and a restore refuse over it as over any wallet stored here. Create in a tab opened before another tab made this browser's wallet opens that wallet, and keeps what that tab keeps (its queued payments, requests and contact card); only a wallet still unused starts afresh.

Automatic cross-tab reloads use the existing wallet's `reopen` method. When
only retry metadata and revision changed, the replacement retains that session's
backup bookkeeping instead of uploading the encrypted wallet again. Real wallet
changes still make a backup due, failed uploads stay due, and a fresh page open
keeps the normal once-per-session backup.

## Loading without waiting

Nothing on screen waits for the wasm (about 320 KB compressed: `scripts/build-wasm.sh` builds it for size, with libsecp256k1's small tables and URL parsing for ASCII hostnames only), which loads underneath:

- a stored wallet renders at once with the balance, history and BTC price it last showed, kept in `localStorage` next to the keyfile;
- without a stored wallet, `index.html` carries the login screen and a new wallet's Activity prerendered (`client/src/login.jsx`, `client/src/shell.jsx`, rendered by `build.mjs`), so both show before any script runs. The browser title and login heading read Shielded CSV wallet. Create swaps in the wallet at once, and the app takes over from the last tap when its script arrives. A wallet is made in the background meanwhile (under the wallet lock it reads the stored keyfile once, and stops if that read fails: taken for no wallet, the read would let it clear one another tab has just restored), marked unused in IndexedDB first, and only where that mark is kept: a restore could never replace one made without it, so in a browser without IndexedDB Create makes the wallet instead. Taking the wallet as the user's (Create, a gift link, a page opening the stored wallet) clears the mark; a mark that cannot be read or cleared fails the take, which a call waiting on the open tries again, since a mark left on a wallet in use would let a restore in another tab replace it. A restore reads the mark the same way, and fails to be tried again where it cannot: told instead that the browser holds a wallet, the user would reload, the reload would take the unused wallet as theirs, and no restore could replace it after. A restore that commits always clears the mark, whatever it read: a restored wallet is never the unused one. Inside a wallet call, a gift sweep's destination, the faucet's receiving address, the request a sign-in's return redeems a claim token for, and the welcome's request again once its captcha is solved (before the POST that authorizes the payment), are checked the same way, against the keyfile stored and not the open wallet's memory: an address issued there whose save failed is in neither stored copy. A check hands out nothing either for a keyfile saved in this tab and not yet shared between tabs (the write that shares it failed): another tab can have saved a different keyfile at the same count meanwhile, without the addresses this one issued, and which of the two stands is settled by the next wallet call, which shares this one or takes the other. Every call tries the share again, so the address shows after the next call that succeeds. While the mark stands, every check of the stored wallet (`checkStored`, which reads the mark in one transaction with the shared keyfile) treats the wallet as one that cannot be told, in every tab: no request is shown or handed out from those issued ahead. That holds whichever tab made the wallet and however this tab's own opening ended, as where another tab removed the wallet during this one's startup and a third made one ahead. Create shows the wallet while the take is under way, so Request shows no address meanwhile, and checks again once the wallet has opened here. Until it can issue a request, the Request screen shows the placeholder, and the code as soon as the wallet has made one: one that cannot be taken from the requests issued ahead (its cache cannot be written) is made under the wallet's lock. A stored wallet that did not unlock only because the shared copy could not be read then (`WalletUnreconciled`) is unlocked again by the next check, and requests that cannot be issued ahead (a full `sessionStorage`) do not keep the wallet from opening. A stored wallet or a gift link hides the prerendered screens before the first paint;
- a gift link (`#gift=…`) opens the wallet screen at once with a banner; a browser that already has a wallet keeps it, and the gift is swept into that wallet. One with none shows the gift landing instead (see [Gifts](#gifts)), and Create a new wallet here makes the wallet behind the banner;
- the wallet always keeps three payment requests issued ahead (`glass_next_request`, in each tab's `sessionStorage`, so two tabs never hand out one address; kept with the identity of the wallet that issued them), so the Request screen and a new amount or message take one without waiting on the wallet's queue; its address is issued and saved in the keyfile like any other, and the next is issued behind it. None is handed out, and Request shows no address, until the wallet stored here is verified to be the one that issued it (`checkStored`, one check giving both the owner and the request shown for it, so that a wallet replaced between two checks cannot have its request shown as another's): the keyfile the wallet's lock would open, the newer of this tab's `localStorage` copy and the one shared between tabs, is read as a wallet of this network with that identity (`GlassWallet.keyfile_owner`). That holds for the request Request held from last time and for a saved request picked to show, which is shown only while the wallet verified is the one whose saved list this tab has open. The keyfile also has to hold the request's address (`GlassWallet.keyfile_addresses`): an older file of the same wallet, restored in another tab, has the same identity but not the addresses issued since, and a payment to one of those is not received until the wallet issues it again, so such a request, held, saved or issued ahead, is not shown, and one issued ahead is dropped. The check is made again when a request is made on the pad, and decides the any-amount request behind it as well, so another wallet's is not left on screen in its place; and when the amount and message are cleared, before the request held from before shows again. While Request is open, what it shows is checked again (`recheckShown`): the request, and the saved request picked to show. An address on show is taken off the moment another tab saves, replaces or removes the wallet (`wallet_changed`, `wallet_reloaded`), and shows again once a check made outside the wallet's queue finds it still held by the stored wallet, so no call this tab has queued holds the old address on screen; a check still under way when the change came is started again. A saved request no longer held stops showing. The check is made again after every refresh too, which fails once the wallet is gone: when the wallet verified is no longer the one Request was checked for, or cannot be told while a request is on show, what shows is replaced as on a new opening. A check that fails shows no address; a request that cannot be taken because its cache cannot be written is made under the wallet's lock. It needs the wasm, so the QR shows once that has loaded, not in the first frame. Requests kept under another owner, as after a restore or a removal in another tab, under a wallet made before the network restarted as another, or under no owner, are dropped. Where the shared copy cannot be read, none is handed out, and none is issued either, as no wallet call runs then;
- a payment returns to Activity as the slide completes: its pending row appears there and the balance flashes; a failure shows as a banner there with a retry. A payment the wallet made whose publisher did not answer is not retried, which would pay twice: the banner says it is being sent, and the background cycle sends the same sigil again until the publisher's receipt is in. If publishing failed before a sigil was signed (the vRPC or the publisher out of reach), the cycle publishes the payment once they answer. A proof the payee's courier did not take (the row says "Not delivered, retrying") is posted again on every cycle until it does.

The build (`build.mjs`) names everything under `dist/assets/` by content hash and writes brotli and gzip copies; `server.js` serves those with a one-year immutable cache and revalidates `index.html`, which preloads the bundle and the wasm and carries the stylesheet and `client/network.json` inline. Each page carries a Content-Security-Policy meta tag the build writes: scripts only from the site itself, the page's own inline scripts by their SHA-256 hashes, and `'wasm-unsafe-eval'` for the wallet, with `object-src 'none'` and `base-uri 'none'` (connections are left open, since couriers are the user's to add). `server.js` adds `frame-ancestors 'none'` and `X-Frame-Options: DENY` to every file it serves, so no other site can frame the wallet; a header only, since a meta tag cannot set it, so any other server for `dist/` should send them too. It also sends `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer` (the page's address goes nowhere) and a `Permissions-Policy` that leaves only the camera (QR scanning) to the page. `server.js` logs no requests, so a `?pay=` query from the `web+scsv` handler is not logged here; a proxy in front logs what it is set to log.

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

Open http://localhost:3000. `client/network.json` points the wallet at that node and its courier; it is built into `dist/index.html`, so rebuild after editing it. Set `marker` and `publisher_key` to the values in the node's config (`marker`, empty if unset, and `[publisher] pubkey`). Set `validator` to the node's `[validator] pubkey` to verify its root signatures. Under validator sequencing the validator is the publisher: leave `publisher_key` out (or set it to the validator key; any other is refused), and the validator key contributes to the [network identity](../docs/consensus.md#network-identity) as both publisher and sequencer, along with the consensus version, windows, sequencing mode and DA marker. Under L1 sequencing a new validator key reaches the wallet only in a new `network.json`; it keeps the network identity and genesis root (see [rotating the validator key](../docs/wallet.md#rotating-the-validator-key)). The deploy workflows copy these settings from the node config they install and fail the build if a setting cannot be read. To try the faucet locally, run `glass faucet --config <file>` with `[faucet] welcome_addr` set to a loopback listener (see [the example config](../config/glass_coins.example.toml)). Point the app server's `FAUCET_WELCOME_URL` at that listener's `/welcome`, and configure `"faucet": "<faucet URL>"` and `"captcha": "<app-server URL>/create"` in `client/network.json`. Rebuild the app after changing that file. No OAuth provider is needed for welcome submission. To offer login claims instead or as well, configure `[faucet.github]` or `[faucet.x]` with its provider's OAuth `client_id` and supply its secret in the config or `GLASS_FAUCET_<PROVIDER>_SECRET` environment variable. For a custom OAuth endpoint, set its `auth_url`, `token_url` and `userinfo_url` as described in the faucet config. Add the faucet URL to `client/network.json`; login claims need no `captcha` entry or app-server welcome listener. Configure the OAuth callback as `<faucet URL>/callback/<provider>`, `[faucet] app` as the faucet page URL (`http://127.0.0.1:3000/faucet-page` locally), and `faucet_page` in the wallet network configuration. The page and login endpoint must be on the same site so the login's same-site check accepts it; use `127.0.0.1` consistently instead of mixing it with `localhost`.

## Metrics

Anonymous onboarding metrics are off unless `client/network.json` has a `metrics` key, the URL of a wallet server's `/metrics` (`https://example.org/metrics`); the checked-in file has none, so local and self-hosted builds send nothing, and only [the deploy](#deploy) sets it, to the demo host's own server. With it, the app (`client/src/metrics.js`) sends a bare `POST <metrics>/<milestone>`, with no body, the first time the wallet in this browser reaches each of four milestones: `wallet_created` (Create, or a gift link that made the wallet), `first_coin_received` (a coin credited from a courier or a proof file), `first_payment_sent` (a payment of its own on-chain) and `backup_restored` (the 12 words restored a wallet from its backup). A flag per milestone in `localStorage` (`glass_metric_<milestone>`) keeps each to once, so clearing the site's data counts them again. Nothing else is sent: no wallet id, address, amount, courier or time. A failed request is not retried and never touches the wallet. They go to the wallet server, not a courier, since a wallet may use another courier or none.

`server.js` answers `POST /metrics/<milestone>` for those four names only (404 for any other) with 204, ignoring any body and keeping no address or header, and adds one to that milestone's count for the day (UTC). `GET /metrics` returns the counts, `{ "2026-11-05": { "wallet_created": 3, … } }`. They are saved to `METRICS_FILE` (default `metrics.json` in the working directory) at most once a second after a count and when the server stops (SIGTERM or SIGINT), through a temporary file renamed over it, and loaded at start; a file that cannot be read or does not hold a JSON object starts the counts afresh. The counts are public to anyone who can reach the server, as is what they count.

## Captcha

Every new wallet starts with coins, minted in the browser without a faucet, paid by the faucet with one, so making wallets is getting coins. Where `client/network.json` has a `captcha` key, the URL of a wallet server's `/create` (`https://example.org/create`), a new wallet asks it first (`client/src/captcha.js`): the first three wallets a client makes in a day (UTC) go ahead, and after those it answers with a proof-of-work challenge, solved in a worker (`client/src/captcha-worker.js`, a fraction of a second on a desktop, longer on a phone) and sent back. The checked-in file has no `captcha`, so local and self-hosted builds behave as before, and only [the deploy](#deploy) sets it.

Without a faucet, Create reads Verify you're human once the server asks for the captcha; a tap solves it and asks again with the solution, and the wallet is made and minted once the server accepts it. The wallet is then not made ahead on the login screen (its coins would be minted before the server allowed it), so Create makes it at the tap, as in a browser without IndexedDB, and a Create tapped on the prerendered login waits for the app; and a gift's new wallet is not minted coins at all: the gift is what it gets.

With a faucet, nothing is minted here, so a wallet is made ahead and Create shows it at once, as without a captcha. Once Create (or a gift link) has taken the new wallet, it sends the server the request the faucet pays (see [The faucet](#the-faucet)), solving the challenge itself if asked (no one is asked to tap: a wallet already made has nothing to wait for), and the server, once it lets the wallet through, asks the faucet's welcome listener (`FAUCET_WELCOME_URL`, e.g. `http://127.0.0.1:8141/welcome`: [`[faucet] welcome_addr`](../docs/wallet.md#faucet), loopback only) to pay it ₿ 5. The faucet queues it and pays the queue in batches, many new wallets on one sigil, so the welcome shows as Announced from Faucet once its sigil is accepted (seconds when the faucet is idle, after the faucet's last payout lands in a burst) and in the balance once it lands. A wallet whose welcome fails starts at ₿ 0, with its Asked Faucet row reading Not queued. Retry on that row, or Ask Faucet on Request, submits the wallet's saved payment request to the app server's `/welcome-retry` endpoint. The app solves the required proof-of-work challenge under the hood, and the row says how it went: Queued for a new or pending payment, Recovery requested with Retry for redelivery with known targets, an acknowledgement notice with no pending row when recovery targets are unknown, and Not queued with the reason for a failure. Concurrent asks share one submission; after a failure, ask again for the same saved address. Acceptance acknowledges the request, not a new payout or spendable balance. A queued address is reused, and an already-paid address schedules recovery of its existing proof without issuing another coin, even when the faucet has no balance left. Recovery does not replenish a spent welcome. Retries always require a proof-of-work challenge without consuming free creations.

The challenges are [ALTCHA](https://altcha.org)'s, self-hosted: `server.js` makes and checks them with `altcha-lib` (MIT; its notice heads the worker the build writes), PBKDF2-SHA-256 signed with an HMAC key, and nothing goes to a third party. `server.js` answers `POST /create` (`{ request }`, the request for the faucet's welcome, where there is a faucet) with `{ welcome }` when the wallet may be made, `welcome` whether the faucet queued its welcome (with the faucet's `payment_status` when it accepted, see [The faucet](#the-faucet)), else `{ challenge }`; the client sends back `{ challenge, solution, request }`. Any other body than `application/json` is refused (415): such a request needs a CORS preflight, which the server never grants, so another site cannot use up a visitor's free creates. A creation or retry challenge expires after ten minutes and counts once: the server keeps the solved ones' nonces (the last 10 000) in memory. The key is `CAPTCHA_HMAC_KEY` in the environment (any string); without it the server makes a random one at start, and a challenge handed out before a restart then no longer verifies. The count is kept in memory only, by an HMAC of the client's address under a key made at start and never stored, for at most 100 000 addresses a day (any further one needs the captcha), and resets each day and on restart. The client's address is the last entry of `X-Forwarded-For` when the request comes from this host (Caddy, which sets it to the address it saw), and the connection's address otherwise; an IPv6 address counts by its /64, the block one subscriber holds.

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

A merge to `main` automatically deploys both wallets and their faucet services.
The main `Deploy` workflow installs main-wallet and its welcome-only faucet,
verifies their HTTPS endpoints, then calls the reusable staging workflow for
dev-wallet and `dev-faucet.ideal.group` from the same commit. Main failure
skips dev. Each network keeps its own configuration, keys, data and GitHub Environment; a
shared source revision does not share ledger state. The parent concurrency
lock serializes complete main-then-dev deployment pairs without cancelling a
running deployment. Manual main-ref dispatch remains available for recovery.

Main keeps automatic welcome payments and welcome retries, with its faucet API
at the wallet's `/faucet` and its retry page at `/faucet-page`. Its workflow has
`FAUCET_SOCIAL_ENABLED: "false"`: campaign/provider variables are ignored, no
OAuth secrets are sent to the host, and the separate `faucet.ideal.group` Caddy
site and HTTPS checks are omitted. The faucet wallet and host credentials are
kept: a secrets file an earlier deploy installed stays in
`/etc/glasscoins/faucet.env` and is still read by the faucet, but with no
provider configured it has no sign-in to use them for.
Staging keeps its own campaign and GitHub/X configuration independently.

To activate main social login, change that single workflow line to
`FAUCET_SOCIAL_ENABLED: "true"` and deploy. The existing `FAUCET_HOST`, campaign,
client IDs and secrets supply the configuration; DNS and provider callbacks
must already be ready as described below. The build renderer
(`deploy/configure-main-faucet.py`) selects matching browser/server URLs and
appends `deploy/faucet.caddy` only when enabled. With the faucet on a host of
its own, the main faucet page then takes direct claims as staging's does. The
token issuer stays the
same in both modes, and neither mode uses browser minting for new wallets.

To try a change on staging before it merges, dispatch `Deploy staging` by hand
from its branch: `gh workflow run deploy-staging.yml --ref <branch>`. The run
builds and deploys that ref to dev-wallet and `dev-faucet.ideal.group` under
the `staging` Environment and its deployment lock, and does not touch the main
site. Staging then runs that branch until the next merge to `main` deploys
main's revision again. The `Deploy` workflow itself deploys only from `main`,
so dispatching it from another branch deploys nothing.

Previews and main's own staging deploy share one concurrency group, so two
deploys never overlap on the staging host. GitHub keeps a single waiting run
per group and cancels an older waiting one, so a preview dispatched while a
merge's staging deploy is waiting cancels it: check Actions for a running
`Deploy` before dispatching, and re-run the cancelled job if it happens.

Main uses the demo host's existing server; dev uses the server selected by the
`staging` Environment's `DEPLOY_HOST` (`dev-wallet.ideal.group` for the current
installation). Each faucet DNS record must point at its corresponding wallet
server. The legacy `validator-demo` / `deploy-l2.yml` network is separate and
is not the dev-wallet deployment. No branch copying or manual second deploy
is required for main and dev.

Dev's existing independent faucet service remains in use; its network config
sets `faucet` to `https://dev-faucet.ideal.group/faucet` and `faucet_page` to
`https://dev-faucet.ideal.group/`. Only its public API and callback/page URLs
move. Its token issuer keeps the old wallet-origin name, and its ledger,
courier, bridge, campaign settings and server-side secrets stay in the staging
configuration. The `L2_FAUCET_*` settings belong to the older L2 network and
are not read by staging. GitHub and X must allow the dev callback URLs:

- `https://dev-faucet.ideal.group/faucet/callback/github`
- `https://dev-faucet.ideal.group/faucet/callback/x`

The dev page and assets reach the existing app on loopback port 9550, and its
API reaches the existing faucet on 9540. The welcome listener on 9541 stays
private. Caddy obtains certificates after DNS is ready; HTTPS checks retry to
allow first issuance. These changes do not change signing or persistence
encodings, and do not establish protocol security.


Before enabling main social login, point the DNS A/AAAA records for
`faucet.ideal.group` (the `FAUCET_HOST` set once in `deploy.yml`'s `env`) at the
demo server and allow HTTPS certificate issuance. Caddy serves the page,
static assets and faucet API on that host, while the wallet remains on
`DEPLOY_HOST`. Update the existing OAuth clients' callback allowlists:

- GitHub: `https://faucet.ideal.group/faucet/callback/github`
- X: `https://faucet.ideal.group/faucet/callback/x`

The existing client IDs and secrets can stay. Update a provider's website or
homepage URL to the faucet page if configured there. `[faucet] url` sets the
new callback base, and `app` the page that receives its outcome. The deployed
`issuer` explicitly keeps `https://DEPLOY_HOST/faucet`, the previous token
name: changing it would change seed-derived requests and token challenges,
breaking an existing campaign's enrolments and unspent tokens. This is a
routing/configuration change; no token, signing, keyfile or ledger encoding
changes. The old main-origin API route remains available for existing clients.


[The deploy workflow](../.github/workflows/deploy.yml) builds the app with the node and rolls both out to the demo host; units and Caddyfile are in [`deploy/`](../deploy). Where the host was once reached at another address (its bare IP address, before it had a name), the `DEPLOY_FORMER_HOST` variable has Caddy send that address's visitors on to the present one; a wallet saved in the browser under the old address does not come along, since storage is per origin, and is restored from its words. It sets `metrics` and `captcha` in the built `network.json` to the demo host's `/metrics` and `/create`. With `FAUCET_SOCIAL_ENABLED` false, `faucet` and `faucet_page` use that wallet host's `/faucet` and `/faucet-page`; with it true they use `https://faucet.ideal.group/faucet` and `https://faucet.ideal.group/`. The app's unit keeps the counts in `/var/lib/glasscoins/app/metrics.json`, outside the app directory each deploy replaces. It also runs [the faucet](../docs/wallet.md#faucet) ([`deploy/glasscoins-faucet.service`](../deploy/glasscoins-faucet.service), configured by the `[faucet]` section of [`deploy/glass_coins.toml`](../deploy/glass_coins.toml)) with the campaign the repository's `FAUCET_CAMPAIGN` variable sets when `FAUCET_SOCIAL_ENABLED` is true (lines of the faucet's config: `campaign_start` and the campaign's amounts and limits) and, with it, whichever sign-ins are configured (`FAUCET_GITHUB_CLIENT_ID` and `FAUCET_X_CLIENT_ID`, with their `FAUCET_<PROVIDER>_SECRET` secrets). With social login disabled, or without `FAUCET_CAMPAIGN`, it runs in welcomes-only mode: new wallets are paid ₿ 5 through its welcome listener on `127.0.0.1:8141` (which Caddy does not proxy; the app unit's `FAUCET_WELCOME_URL` names it) and asking the Faucet again on Request submits to the app server's welcome retry endpoint once its capability check succeeds. The first start mints the faucet's own balance, and a node data directory that has to start over takes the faucet's with it.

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

**Staging.** [The reusable dev workflow](../.github/workflows/deploy-staging.yml) is called automatically by the main deployment after it succeeds, so staging runs main's binary and main's wallet from the same source commit, with its own configuration. Only the main site is restricted to `main`: the `Deploy` workflow deploys from no other ref. `Deploy staging` runs for `main` when called that way, and can also be dispatched by hand from any ref to try a change before it merges, in which case staging runs that ref until the next merge to `main`. It is a network of its own with a dedicated DA marker whose configuration differs from the demo network's in three ways, all in [`deploy/staging/glass_coins.toml`](../deploy/staging/glass_coins.toml): the validator sequences it, the faucet runs a campaign with GitHub and X sign-ins, and a bridge pays [withdrawals](../docs/wallet.md#withdrawals) on Mutinynet behind a post gate. The gate looks posts up at a stand-in for X the site serves under `/x-standin/` ([`x-standin.mjs`](../deploy/staging/x-standin.mjs)), which answers for posts made on its own page and asks X for any other, so a withdrawal can be tried without posting anywhere. [`network-json.py`](../deploy/staging/network-json.py) writes the app's `network.json` from that config: the staging origin, the sequencing mode, and the validator, publisher and bridge keys the node runs with. The job runs on the runner labelled `chat-demo`, in the `staging` GitHub Environment, which holds `DEPLOY_HOST` (the site's host name), `DEPLOY_HOST_KEY` and `DEPLOY_SSH_KEY` and nothing else. The keys stay on the host, in `/etc/glass-faucet-test/node.env` (`GLASS_DA_SECRET`, `GLASS_VALIDATOR_SECRET`, `GLASS_BRIDGE_PAYOUT_SECRET`) and `/etc/glass-faucet-test/faucet.env` (the two OAuth client secrets), made there by hand; the job neither reads nor writes them, and fails before installing anything on a host without them, without the `glass-faucet-test` user, or whose Caddyfile does not import `/etc/caddy/conf.d/*.caddy`, where the site ([`site.caddy`](../deploy/staging/site.caddy)) is installed as a file of its own and put back as it was if Caddy refuses it. The ledger, the courier's data and the bridge's claim log are kept across deploys in `/var/lib/glass-faucet-test`. The bridge refuses a store of another format, even an empty one, so its directory is named for the store format (`bridge-v2`); a format change points the config at a fresh directory and leaves the old store (`bridge-v1`) in place; if the node exits with status 65 the job moves the ledger files to a dated backup there, keeping the signed-block log and the pending queue, and the node replays the network from `scan_start_height`; if it exits with status 66, which a change of consensus version on `main` causes, the log and the queue go to the backup too and the node starts a new network from the same height (see the validator-sequenced network below). The faucet keeps its wallet and enrolment records under `/run`, so each deploy starts it with none: an account that signed in before a deploy can enrol again after it, from a new wallet, since a browser wallet that enrolled earlier still holds the old enrolment. Changing the campaign's dates or amounts, the gate's epoch or a client id is a change to the config file, deployed like any other.

To deliberately reset staging at the same consensus version, choose a new, non-overlapping DA marker in the staging config. Before deploying it, stop the staging node and move its whole archive directory to a backup location, including the signed-block log and pending queue. A status-65 rebuild keeps the signed state for recovery of the same network. The next staging build takes its marker from the new node config.

**The validator-sequenced network.** On the `validator-demo` branch, [the deploy workflow](../.github/workflows/deploy-l2.yml) is a second workflow beside main's: a standalone demo of validator sequencing, triggered only by that branch (and by hand), running in the `l2-demo` GitHub Environment and rolling out only a second network beside the first on the same host. It never installs or restarts the first network's node, app, faucet, config or data, and only adds the site import to `/etc/caddy/Caddyfile` if absent, so a push to that branch cannot change the web wallet main deploys. It installs: a second node ([`deploy/glass_coins_l2.toml`](../deploy/glass_coins_l2.toml), [`glasscoins-node-l2.service`](../deploy/glasscoins-node-l2.service), the binary as `/usr/local/bin/glass-l2`) running `sequencing = "validator"` with a two-second block time, its own data directory under `/var/lib/glasscoins/node-l2`, its own DA marker and its services on `127.0.0.2:9280`–`9330` (a loopback address of its own, so the other nodes on the host, all on `127.0.0.1`, cannot take its ports; the job refuses to install while any of them is held by another process); a build of this app with a `network.json` of its own (`"sequencing": "validator"`, that network's DA marker, its validator and publisher keys, every endpoint under `https://<host>:8443`), served by a second `server.js` on `127.0.0.2:3001` ([`glasscoins-app-l2.service`](../deploy/glasscoins-app-l2.service), its own metrics file under `/var/lib/glasscoins/app-l2`, no faucet: new wallets mint their starting coins in the browser); and Caddy's site for both on port 8443 of the same address ([`deploy/l2.caddy`](../deploy/l2.caddy)), installed as `/etc/caddy/sites/l2.caddy`. That site shares the first site's certificate (the ACME challenges still run on 80 and 443), and the host's firewall has to let 8443 in.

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

The `l2-demo` Environment holds everything the job uses: `DEPLOY_HOST` and `DEPLOY_HOST_KEY`, `DEPLOY_SSH_KEY`, the `L2_VALIDATOR_PUBKEY` variable (an x-only public key, hex), the `GLASS_L2_VALIDATOR_SECRET` secret it derives from (a 32-byte secret, hex), and `GLASS_L2_DA_SECRET`, a funded Mutinynet key of this network's own; the job's first step fails naming whatever is unset. Under validator sequencing the validator is the publisher, so the network has no publisher key of its own. The keys are this network's own, never the demo keys. A key pair can be made with `openssl ecparam -name secp256k1 -genkey -noout | openssl ec -text -noout`: the secret is `priv`'s 32 bytes (drop a leading `00`), the x-only public key the 32 bytes after `pub`'s leading `04`. The workflow passes both secrets through `node-l2.env`, installed as root with group `glasscoins` and mode 0640. The node reads them from its environment; they never enter its command-line arguments. Config substitution handles public keys alone: [`render-l2-node-config.sh`](../deploy/render-l2-node-config.sh) renders the node config once, early in the job, into a private directory of the runner's, putting the validator's public key and `L2_SCAN_START_HEIGHT` in place of their placeholders, and both the app's `network.json` ([`network-identity.py`](../deploy/network-identity.py)) and the staged `glass_coins_l2.toml` are that one rendered file, so the app is never built from other settings than its node is installed with; an always-run step removes it. Local staging uses a private temporary directory and an EXIT cleanup trap; all remote install inputs (the binary, app, config and units) share a root-owned `mktemp` directory removed by an always-run cleanup step, including after failed copies or installs. The job expects a host `main`'s deploy has set up (the `glasscoins` user, Caddy and the certificate) and fails before touching anything otherwise.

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
verified Environment origin while preserving the validator key and marker.
Under validator sequencing the validator is the publisher, so the publisher
compared is the effective one: the `[publisher] pubkey` a config names, or the
validator key when it names none. An installation whose config names a
publisher key other than its validator key was a network with a separate
publisher. No config this version accepts matches it, even with the same
validator key and marker, so it is refused and that network must be
provisioned again explicitly.
The install guard ([`verify-l2-network.py`](../deploy/verify-l2-network.py))
refuses a config whose network identity differs from the installed one: the
marker, the validator key, the effective publisher key, the scan origin, `uniqueness_window`,
`max_anchor_age` and `sequencing` as the node reads them (`""`, 10000, 100 and
`l1` when unset), so stating a default the installed config omits, or the
reverse, is no change, while any other value needs a new network.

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
scan checkpoints (of sidecar format 23, or of format 21 or 22 from a first install
interrupted before it), an empty initialized publisher SQLite cache and a publisher
log that is exactly its first line, the consensus version the node writes when
it first opens the directory. SQLite reads
use a private copy opened writable to allow its WAL/SHM setup; the node's
original files remain unchanged. Any log holding an event, pending queue (including a temporary write), history beyond genesis,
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
unposted blocks, are replayed before sequencing resumes. This applies to
on-disk format upgrades as well as reorganisation recovery. A damaged or
unreadable signed log stops startup rather than being discarded.

A consensus upgrade is the one case in which the signed log goes too. The
node then exits with status 66, which says the log is of another consensus
version and cannot be replayed under this one
([consensus](../docs/consensus.md#sequencer-recovery-indexing-and-service-limits)).
On that status alone, this deploy and the staging deploy move the log and the
queue into the dated backup with the ledger and start a new network under the
same keys and scan start height. Coins of the old network are gone, though
its receipts and signed roots still verify under those keys
([status](../docs/status.md)). The job page shows a warning when this
happens. Courier
data stays, and on staging so does the bridge's claim log. The demo's backups
are removed after seven days by the prune job; staging's stay until removed
by hand.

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

An ask of the faucet hears its admission status: `new` queues a first payment, `pending` keeps an existing queue entry or proof delivery, and `redelivering` schedules existing proofs for redelivery. The optional `payment_coins` array contains exact 32-byte hex coin identities from sent history for that address, including welcomes and claims. A known empty array means no payout was made yet; omitted or malformed metadata leaves targets unknown. An accepted recovery without target identities clears its pending row and shows an acknowledgement notice without recording a welcome or credit. Known-target recovery requires all exact targets to be credited, not merely any completed payment to the address. Existing received proofs can settle it without another coin, and settlement of a welcome ask, including recovery, records its welcome marker. A `new` admission always remains a new ask despite old browser history. These additive HTTP fields change no signing, keyfile, consensus or protocol encoding.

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
