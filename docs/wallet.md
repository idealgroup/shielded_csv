# Wallet state and payment lifecycle

Read for account keys, signing retries, recovery, backups, or wallet service
changes.
See [payment objects](protocol.md) for coin commitments.

`WalletService` (`crates/wallet/src/service.rs`) is the wallet SDK the CLI and
the browser wallet both run on. Its functions follow the spec's payment flow:
`create_outgoing_coin` (Send), `publish` (Exclude to the attested tip, then
prepare, sign and submit the sigil), `ratchet` (Ratchet), `deliver` (the coin —
pending its sigil, or with a prepare proof of its finalisation once ratcheted
on — to a courier, a file or the platform's download), `receive` (Receive, from
a handoff or this wallet's courier; `complete_incoming` finishes the pending
coins whose sigil has landed), `refresh_publications` (the browser's periodic
DA link lookup and incoming-coin completion), and `update_ledger_state`
(an explicit catch-up using Exclude to the attested tip). The background
refresh queries published and handed-over sigils and their history, keeping
the account's next nullifier private during routine polling. `pay` runs the
sender side for many recipients on one sigil: it hands each its coin pending as soon as the
receipt is held, then waits for the account's own ratchet up to a caller-given
timeout with a caller-supplied `sleep`. Service endpoints are
deployment configuration: each frontend builds the `Network` from its own
flags or config, and the keyfile never stores them.

A `pay` that fails says whether it may be repeated. Its coins are saved before
`publish` runs. If `publish` fails before it signs anything (the vRPC or the
validator out of reach, the publisher on another consensus, the next key
already spent), nothing binds the account to those coins. A `pay` given time
to wait (a non-zero timeout, as the CLI's) unmakes them: the wallet is saved
as it was and the error is the cause's own, so paying again pays once. That
save may report an error after storage took it; storage read back then holds
the wallet without the coins, which is also what the next backup uploads, so
no backup or restore brings an unmade payment back. Left
in the wallet, they would be paid by its next sigil together with the retry's
coins. In every other case the coins stay and the failure names them
(`Error::PaymentAfterSpend { ids, cause }`; `paymentIds` on the browser
binding's error): once a sigil is signed, if storage is not known to hold
the wallet without the coins (the save that unmakes them failed, and storage
read back holds something else or cannot be read),
and for a zero-timeout `pay` or `pay_deferred`, whose callers (the browser
wallet's cycle, the faucet's background step) publish what a failed attempt
left. Such a payment must not be made again; `publish` sends its sigil, the
same one if it was signed.

A later `pay` finds that sigil pending. With time to wait and no receipt
held, it first sends the sigil again, once it is seen not to have landed,
since only `publish` resends and waiting on the ratchet alone could wait for
ever; if the sigil still does not land it fails with why the resend failed,
else `PublicationPending`. With a zero timeout it sends nothing and fails
with `PublicationPending`.

An interrupted `pay` can be recovered while its attempt record is still durable. The process can be
killed, or a browser tab closed, anywhere between the save that holds the
coins and the return: while the publisher is asked for its consensus, while
the exclusion range is fetched, or in the pauses before a resend. Nobody was
then told how the payment stood, and the keyfile may hold coins no sigil
covers, which the wallet's next sigil would pay together with a repeat's. So
the save that holds a `pay`'s coins also records the payment as under way
(`PaymentAttempt`: its payment ids, the account state, blind and proof from
before the coins, and the paid-request tombstones and the request records as
they were before it, which an unmade payment puts back whole, in their order), and
the record is dropped,
with one more save, immediately before returning its result. The running
wallet keeps the record until storage is known to hold that save
(`drop_payment_record`), so a caller that stops waiting during the save
leaves the record for the running wallet to act on, as a reopen of what
storage holds would. A save that reports failure never counts as made, even
if storage reads back what it wrote (a keyfile renamed into place whose
directory could not be synced may come back old after a power loss): the
record stays and the outcome is uncertain (`Error::PaymentOutcomeUncertain`).
A caller can also stop after storage wrote that save and before it finished,
leaving storage with the coins and no record. So a payment the running wallet
unmade for a caller that stopped waiting is saved, unmade, before the next
call that can save the wallet or back it up (`settle`: `pay`, `withdraw`,
`publish`, `ratchet`, `receive`, issuing an address, changing contacts and
the rest, before it changes anything), and
storage agrees with it again. The same goes for an uncertain
`withdraw` whose last save reported failure after writing. A caller can
also stop while the save of a freshly signed sigil is under way, and storage
may or may not hold the sigil. The next of those calls reads storage back
first: a sigil storage holds stands, as after a process killed once its sigil
was saved, and that call is refused once with `Error::PaymentInterrupted`; a
sigil storage does not hold went nowhere (it is submitted only after it is
saved), so the payment is unmade and saved so. Storage is read with the
configured prover, as a reopen would read it. Storage that cannot be read, or
holds a keyfile that does not decode, fails the call and leaves the question
for the next, as does a caller that
stops waiting for that read. No save writes the sigil while the question is
open: one that would is refused (`Error::PaymentOutcomeUncertain`) unless
storage already holds it.
A caller that loses the result after this save must reconcile its payment history before resending. A
record found later is of a `pay` that stopped part-way, since a wallet is
opened only under its storage's lock (the keyfile's lock file, the browser's
Web Lock across tabs):

- **Nothing was signed.** `WalletService::open` unmakes the coins
  (`Wallet::unmake_payment`): the account goes back to the recorded state and
  proof, the transfers and their coins go, and the requests they paid are
  listed again. The balance and history are then as before the `pay`, and
  making it again pays once. Dropping the payment future also restores the
  unsigned account in memory before another operation can use the service. The unmade wallet is a later revision held in memory; the next
  save stores it (a backup saves it before it uploads, so the backup never
  holds the coins), and until then every open unmakes the coins again. Coins
  are unmade only if the wallet is exactly the recorded state plus those
  coins: no sigil pending, the payments its newest transfers and newest sent
  coins, none finalised, the anchor and received coins
  unchanged, and the recorded state verifying under its proof and committing
  to the sent coins that are left. Anything else is treated as signed.
- **A sigil was signed.** `publish` saves the signed sigil, with the coins
  and the record, before it submits it, so a sigil that could have reached
  the publisher is always in the keyfile and its coins are never unmade: no
  state exists in which a signed sigil is out and the wallet still takes the
  coins for unsigned. A sigil signed in memory whose save did not happen
  never left the process. The payment stands, in history as any other, and
  `publish` and `ratchet` (the browser wallet's cycle) carry it on. The next
  `pay` is refused once, making nothing, with
  `Error::PaymentInterrupted { ids }` naming the payments that stand; the
  refusal drops the record, so a `pay` after it is a deliberate second
  payment and goes ahead. The refusal is the answer whatever the save that
  drops the record does: a save that fails leaves the record, and the next
  `pay` is refused once more, still making nothing. The browser binding's error for it carries no
  `paymentIds`: this attempt made nothing.

A browser does not kill a page outright. When a tab is closed, reloaded or
navigated away, its requests are aborted and the code waiting on them runs on
for a moment: long enough for a `pay` to take the abort for the publisher's
failure, return, and save that it had, dropping the record with the coins
still there for the next open to publish. So the browser binding's transport
(`TimeoutTransport` in `crates/wallet-wasm`) listens for `pagehide`, and a
request that finishes once the page is being left suspends: the call
stops where it was, as a killed process does, and saves nothing more. A
`pageshow` (a page brought back from the back/forward cache) ends that.

A caller can also name what it asked for: each `Recipient` may carry an
`intent` (the browser passes its queued sends' ids), at most 128 bytes and
named once per `pay`, saved on that payment's transfer in history
(`Transfer::intent`) in the save that holds its coin. It is kept as long as
the payment is, so a queued send asked again after any number of other
payments is still found. A `pay` naming an intent already paid makes nothing,
for any of its recipients, and fails with `Error::IntentPaid { intents, ids }`,
naming the intents found and the payments made under them; the browser marks
those queued sends done and gives the other recipients back to Send to review
([web app](../web/README.md)). That covers what the attempt record alone
cannot: a caller that lost the answer after the record was dropped, as a tab
that closed, or whose queue write failed, before it marked a queued send
done. A payment unmade as interrupted takes its transfers, and so its
intents, with it, so asking again pays once.

A `Recipient` may also carry `require_unpaid`, set for a request paid from where
it was listed as open (an Activity row): before making any coin, `pay` checks the
signed request's hash against the wallet's paid and dismissed records, and refuses
a batch that names that request twice, with `Error::RequestAlreadySettled`. A
listing left open in another tab, whose request this tab paid since, is refused
rather than paid again. `Recipient::listed` names the listing itself
(`Listed::Received`, a contact's request by its record id, or
`Listed::Introduced`, one an introduction carried, by the introduction's card
mailbox and the request hash), and `pay` refuses the same way unless that very
listing still holds the request open: the contact's record still `Open`
(not cancelled by the contact, declined or paid), or the introduction still
waiting and still carrying it, and not recorded as dismissed from that introduction's
card. A row left showing a request that was since cancelled, or whose introduction was
dismissed (which records the request as dismissed from that card, and saves that, before
it deletes the entries), is not paid from, in this copy of the wallet or another. Naming a listing asks for the
`require_unpaid` check too, whatever the caller sets: a request listed as open is one
paid from where it was listed.

A failed `pay`, `give` or `withdraw` says what it did (`Error::payment_outcome`,
the wasm's `paymentOutcome`): `Made` once its coins were saved
(`PaymentAfterSpend`, `WithdrawalAfterSpend`), never to be made again, `Unknown`
where storage could not confirm the outcome (`PaymentOutcomeUncertain`), and
`NotMade` for every other failure, which made nothing in that call: a refusal
before any coin (`IntentPaid`, `PaymentInterrupted`, `DisclosureChanged`,
`RequestAlreadySettled`, a bad request or amount) or coins unmade. Front ends
read the outcome there, not from the history, which another caller of the
wallet may change between two reads.

A failure to save the completed attempt reports an uncertain outcome. The browser
keeps the queued intent for reconciliation. Nothing is awaited between that save
and the return, so a caller cannot be stopped after the record is gone and before
it has the answer: the paid requests leave the list at once, and their courier
entries are deleted by the next pull, which finds them tombstoned. A caller
stopped inside that save itself can still lose the answer with the record gone;
one that pays under an intent is then refused when it asks again. `pay_deferred` records nothing: the faucet keeps
its own record of each payout against the wallet's history, and after a
restart publishes the coins it finds there.

`withdraw` is covered as `pay` is. The save that holds a withdrawal's coin,
its opening and its token records the same attempt, and the record is dropped
once that `withdraw` has returned. A withdrawal stopped before anything was
signed is unmade at the next open, or by the next `withdraw`, `pay`, `publish`
or `create_outgoing_coin`: its coin and transfer go, and with them its entry
in `Wallet::withdrawals`, so the script is not counted as withdrawn to
([Withdrawals](#withdrawals)) and the token is not counted as used
(`Wallet::used_withdrawal_token`). The claim, which is what gives the bridge
the coin and spends the token, is made only after the sigil is signed. Before
the coin is made a gated bridge has been asked whether it would take the
token (`POST /tokens/check`, which sends the whole token), which reserves
nothing. So the bridge has seen the token but holds no claim: the token is
still good. Making the withdrawal again then withdraws once. A withdrawal stopped after its sigil was
signed stands with its opening: the next `withdraw` or `pay` is refused once
with `Error::PaymentInterrupted`, and `publish`, `ratchet` and
`claim_withdrawal` (`wallet withdrawals`) carry it on. Unlike a `pay` with
time to wait, a `withdraw` that returns a publication failure keeps its
unsigned coin and names it (`WithdrawalAfterSpend`): its caller was told, and
`publish` signs for it. What the caller is told agrees with what a reopened
wallet finds. If the save that drops the record fails and storage, read back,
still holds the record, the record is kept in the running wallet too. A
withdrawal with nothing signed would then be unmade by the next open, so it is
unmade at once and the failure is the publication's own, naming no withdrawal:
nothing was made, the token is not counted as used, and the browser does not
mark it spent. One that signed stands either way, and the next `withdraw` or
`pay` is refused once, in this process as after a reopen. If storage cannot be
read back, it may hold the coin without the record or with it, and a reopen
finds the one or the other: the record is kept in the running wallet, an
unsigned withdrawal is unmade there, and the failure is
`Error::PaymentOutcomeUncertain` (`reviewPayment` from the browser binding),
naming no withdrawal. The browser then neither spends nor gives back the
token: it stays reserved, and is settled from the stored wallet once no page
holds it (`settleTokens`). Nor does it offer the withdrawal again: Send
closes and the user is pointed at Activity, as for the one-time refusal
below, since the withdrawal may still be in the stored wallet and for a
Lightning address a new attempt fetches a new invoice. A caller that stops waiting on a `withdraw` (drops
its future) has an unsigned withdrawal unmade before any other call can
change or save the wallet, as for `pay`, so a later change is never saved
over a record that a reopen would roll back. The browser binding marks the one-time refusal
(`paymentInterrupted`, with `interruptedIds`), and the app then points at
Activity instead of offering the attempt again
([web app](../web/README.md#withdraw)).

Ordinary `pay`, including with a zero timeout, delivers earlier payments it
ratchets on to their couriers. The faucet instead uses `pay_deferred`, which
publishes without waiting or uploading any proofs, leaving delivery to its
background worker after releasing the wallet lock.

## Rotating the validator key

Under L1 sequencing the validator orders nothing: the network identity names
the publisher key but not the validator key
([consensus](consensus.md#network-identity)), so a new validator key leaves
the network identity, its genesis root and every account made on it as they
were. Rotating it is an explicit trust update for every wallet. The browser
wallet takes the new key in a new `network.json`, which the deploy writes from
the node config it installs (`deploy/network-identity.py`); a CLI operator
edits `[validator] pubkey` in the config file (or passes `--validator`). Until
then a wallet refuses the roots the new key attests, and afterwards it
refuses the old key's: a root counts only under the one key a wallet pins
(`SignedRoot::checked_root`). Nothing a wallet fetches from a service changes
which key it pins. The browser wallet's saved requests and other UI metadata
survive the rotation, since they are kept under the network identity
([web app storage](../web/README.md#storage)).

Under validator sequencing the validator is the sequencer and the publisher,
and the network identity covers its key, so a validator key change is a new
network: another genesis root, on which accounts of the old network are
refused (`Error::OtherNetwork`) and the old key's signatures count for
nothing.

## Client root-update

A client fetches proofs from a vRPC, or an archive behind it, neither of which
it trusts or which signs anything. Each proof names the root it verifies under,
and the client has the validator it pins attest exactly that root
(`ValidatorClient::attest_relayed`): from the signature the serving node
relayed in the proof's `AttestedResponse`, if that is the pinned key's over that root,
else by asking the validator (`GET /root/{root}` on `validator_url`). Before
either, it refuses a proof served under another consensus than its own
(`AttestedResponse::consensus`). The
validator signs any root its ledger has had, so it need not be at the tip; one
it has not had is refused, the wallet relies on nothing from that proof, and
the operation is retried (`Error::Unattested`; `pay` keeps asking until its
timeout, both while it publishes and while it waits for the ratchet, and a
courier pull defers the entry). An endpoint that is not a validator, or is one with
another key, is told apart from one that is behind (`Error::NotAValidator`,
`Error::WrongValidator`), since no retry fixes those. `Wallet` takes the result as an
`AttestedRoot` and checks the proof's root equals it. To adopt a newer root the
client catches its account up with Exclude (`Wallet::exclude`): window tiles that
show its current key absent from every block after its **account anchor**, and a
prefix proof that orders the new root against its **ledger state**. The anchor
moves to the new root, and the ledger state to the newer of the two. Each
Exclude step covers up to three tiles. A served range may start with a tile
at the current anchor, so the wallet verifies the range and omits that tile
when proving a step that advances the anchor. Each flow fetches its evidence:
`publish` needs a lifetime exclusion range; `ratchet`
needs the pending sigil's publication; `receive` needs the sender's coin and a
history connection to the receiver's ledger state. The vRPC supplies proofs within its retention and
the archive over all history; the wallet asks both through one layer (see
"Where proofs come from" below). See `crates/wallet/src/wallet.rs`,
`crates/wallet/src/service.rs` (`update_ledger_state`) and
`crates/wallet/src/service/proofs.rs` (`Proofs::consistency`).

A lifetime range has a tile, about 3 KB with its fixed-depth paths, for every
`B` blocks since the anchor, so the wallet takes it in **pages**
(`WalletService::check_lifetime_uniqueness`, which `publish` and
`update_ledger_state` run). It asks for the range to the tip with a cap,
`?max_tiles=` (`RANGE_PAGE_TILES`, 1,023 tiles, about 3 MiB, well inside the
16 MiB the wallet takes in one response; `set_range_page_tiles` changes it,
to no fewer than two). A service whose range to its tip would take more
tiles ends it instead at the ledger right after the block of the last tile
allowed, which is the range to that root and verifies under it. Each page
starts at the account's anchor as the last page left it; the wallet has the
validator attest the page's root, verifies it with
`Wallet::verify_lifetime_uniqueness`, and catches up onto it with Exclude
steps before asking for the next. A full page can end behind the ledger
state, for an account that received a coin while its anchor stayed behind;
its steps are then chained within the ledger state, which stays where it is.
Before a service's full page is taken, its end is placed on the history of
the ledger state: it is the ledger state, or a consistency proof from the
services, verified, shows one extending the other (`Proofs::range_page`). A
page whose end no service chains that way, such as one a vRPC on an
abandoned history serves, attested and verifying, is no answer, and the
next service (the archive) is asked for the page before the wallet moves.
The proof is kept with the page, and chains the catch-up's last step onto
the page's end while the steps before have left the ledger state where it
was, so it is not fetched twice. A page with fewer tiles than the cap ends
at a service's tip, which has to be the ledger state or extend it, as a
single range did, and is the last. A service that ignores the cap and sends
its whole range has sent a full page: the wallet catches up onto it and asks
once more from there. A full page that does not move the anchor is refused
(`Error::InvalidProof`), so no service can keep the wallet asking. The
wallet is saved after every Exclude step but a catch-up's last and after
every full page, so a step or page that fails, or a reload, leaves storage,
and a wallet reopened from it, at the last step made. A save that fails
leaves the wallet in memory where storage has it: if storage, read back,
holds another keyfile, the wallet is put back to the last state saved
(`persist_or_restore`), so a retry makes the lost steps again; if storage
cannot be read back, the wallet is kept as it is and the next save writes
it. `update_ledger_state` saves the catch-up's last step itself, the same
way, and saves whatever storage is not known to hold even when this call
moved nothing, so a retry after a failed save never reports the tip while
storage is short of it. A save can also replace the keyfile and then fail to
make it durable; storage then reads back the new keyfile, and the next
`update_ledger_state` writes those same bytes again, at the same revision,
before it reports the tip. `publish` saves the last step with the sigil it
signs over it: a failed save there keeps the signed sigil in memory, and
every later attempt saves it before the publisher is sent it. A step costs
two proof-service requests and a proof, and a save writes the keyfile
locally, so a save per step adds little to it and loses no step. Neither
caller is harmed by those saves: both run the catch-up with no sigil
pending, `publish` before it signs, and a `pay` whose save of its coins came
first is unmade on reopen as it would be without them. Replacing a stale
sigil saves nothing until the replacement is signed (see below). The `Checks` of a paged catch-up give the tiles of the whole
range, the last page's tip height and service, and the ledger state's
advance over all pages.

Two checks still take a range to a service's tip in one response, and so
are refused for a gap longer than about 5,500 tiles, about 1.1 million
blocks at `B = 200`. Proving a stale pending sigil dead
(`abandon_dead_finalisation`) ranges from the sigil's anchor to the tip: the
account cannot be caught up page by page first, since Exclude is refused
while a sigil is pending, and the sigil is dropped and its replacement's
root taken with no request between them. A wallet whose sigil stayed
unpublished for longer than that gap can therefore neither replace it nor
make any other transition. `behind_its_account`, which tells the Lightning
payout service whether its wallet is an older copy of its account, ranges
from the account's anchor to the freshest tip; a catch-up
(`update_ledger_state`) shortens it to the blocks since.

Each wallet transition runs the spec relation that checks it
(`crates/core/src/relations/state_transition`) through the wallet's prover
(`Wallet<P: AccountProver = Mock>`, which holds it beside the account and does
not persist it): genesis at creation, the outgoing-coin relation on a send,
the incoming-coin relation on a receive, Exclude on a catch-up, ratchet, and
the demo's mint, plus the prepare proof at `finalise` (`f = false`) and for an
old coin (`f = true`, `Wallet::coin_proof`). Every prove call takes a fresh
256-bit seed from the OS (`prover_seed`). The wallet makes its own checks,
keeps the record it holds, makes the transition in place with the
`AccountState` method for it (which returns the witness the relation takes),
and has the prover prove the move from the kept record to the new one. It
stores the returned proof and blind (the opening the prover returns, which
need not be the predecessor's) if the prover accepts; if it refuses, the wallet
returns the state to the kept record (`AccountState::undo`, which also takes
back the coin the transition added), and is as it was. `Wallet::{generate_at,from_mnemonic,from_keyfile,from_backup}_with_prover`
take a configured prover, and a keyfile or backup whose stored proofs do not
verify under it is refused; a prover that refuses genesis is an error
(`WalletError::Relation`) from the first two. The `Mock` constructors without the suffix load a
keyfile or backup with `Mock` under the window its account proof carries.
`WalletService<P = Mock>` likewise has `create`, `open`, `restore` and
`open_gift` with `_with_prover` variants, and `gift_status_with_prover`, and
decides incoming prepare proofs with the wallet's prover.
`create` and `open_gift` check a new wallet against the network
(`Network::check`, as `open` and `restore` do) before saving it, so a prover
for another window saves nothing. `finalise`, `ratchet` and `coin_proof` take
no window: they prove and decide under the window of the wallet's prover,
which matches the account's. `handoff` still takes a caller-supplied window and
refuses one other than the account's, for a finalised coin as for a pending
one. Reading or giving a gift needs no genesis proof: `gift_status_with_prover`,
`give` (whose payment request is signed by the derived gift keys) and
reopening a saved gift account (`open_gift_with_prover`) derive the gift's
keys and address from its secret alone, and the configured prover proves a
genesis only when `open_gift` creates the account in empty storage. The wallet persists the latest account proof, whose statement
is the complete output commitment of that transition. `Wallet::build`
decides the stored proof and opens its commitment with the state and blind
(`Account::verify`). The demo's `mint` is proved like any transition
(`AccountProver::mint`), which only `Mock` does.

The pending sigil is kept **prepared** (`Pending { prepared, sigil, receipt }`):
a `Prepared` whose statement names the sigil by its nullifier digest,
commitment and anchor, and the pending tree `(R, N)` it finalises.
`AccountProver::prepare` decides the account proof, opens its commitment, and
requires the account caught up, `anchor = ledger_state`; `Wallet::finalise`
then signs the sigil at the signed root of that anchor. Ratchet opens the
input state against the sigil the prepare proof names and checks its
publication. A payee uses the prepare proof and the publication to complete a
pending coin.

Pending-payment failure regressions run in both sequencing modes. The L1
cases are in `crates/cli/tests/wallet_service.rs`; the validator-sequencing
counterparts are in
[`pending_payments.rs`](../crates/cli/tests/validator_sequencing/pending_payments.rs),
using the persisted validator-node fixture. The L2 tests exercise replacement
handoffs across reload, delivery retry before the payer ratchets, authenticated
expiry at the anchor-age boundary, queue overflow, invalid proof retry and
credit deferral while the receiver's own ratchet is pending. Receipts must
verify under the validator key, not the publisher key, and every scenario
finishes before any batch is posted to the DA layer. The replacement and
expiry fixtures explicitly model an issuer that signs a receipt but withholds
the candidate. These are functional checks; recursive PCD remains stubbed.
Run them with `cargo test --locked -p glass-cli --test validator_sequencing pending_payments`.

## Account ID, addresses, and keys

An account's **identity** — its account id — is the proven record
`H_ID(ledger.root ‖ nf_0 ‖ salt ‖ ledger.n)`: the ledger the account is bound
to, the digest `nf_0 = H(0x29 ‖ P)` of its genesis key `P` (the first
nullifier), and a secret salt. The wallet derives all three from a seed bound
to that ledger (`ID { randomness, ledger }`), fixed once at `Wallet::generate`
and never moved.
The unproven preimages are domain-separated by a leading label byte, the proven
records by their kind word, and all are **protocol format**
(`crates/core/src/resource/id.rs`, documented side by side there; the two
families in [hashing](protocol.md#hashing)):

| quantity | preimage | role |
|---|---|---|
| identity | `H_ID(ledger.root ‖ nf_0 ‖ salt ‖ ledger.n)` | binds the ledger and the first nullifier; what addresses commit to |
| salt | `H(0x02 ‖ seed)` | hides the identity |
| address blind | `H(0x03 ‖ seed ‖ i_le)` | per-index, so blinds are re-derivable |
| mailbox key | `H(0x15 ‖ seed ‖ i_le)` | per-index secret key `q_i`, used to sign requests and mailbox access |
| address | `H_ADDRESS(identity ‖ blind_i)` | a diversified address, the binding of it to the account: what a coin pays |
| mailbox | `H(0x04 ‖ Q_i ‖ address_i)` | the courier mailbox of an address, `Q_i` the public key of `q_i` |
| key-schedule master | `H(0x05 ‖ seed ‖ accumulator)` | BIP32 master of every ephemeral key; `accumulator` is the signed root of the ID's ledger (`ID::ledger_accumulator`) |
| sigil message | `H(0x06 ‖ cm(σ) ‖ anchor)` | what a sigil's signature is over |
| backup key | `H(0x08 ‖ seed)` | signs the account's backup; its public key names the backup at the courier |
| backup cipher key | `H(0x09 ‖ seed)` | encrypts the backup (XChaCha20-Poly1305) |
| backup message | `H_bak(len ‖ origin ‖ H(previous) ‖ H(backup))` | what a backup upload's signature is over: the BIP340 tagged SHA-256 hash (tag `scsv/backup`) of the courier's origin and the SHA-256 digests of the backup it replaces and the new one ([Backup and restore](#backup-and-restore)) |
| request hash | `H_req(len ‖ hrp ‖ records)` | what a request's signature is over ([payment requests](protocol.md#payment-requests)) |
| faucet token key | `H(0x11 ‖ seed)` | the secret the wallet's [faucet claim tokens](#faucet) derive from |
| note blind | `H(0x16 ‖ note)` | the blind of the address a note derives, `H(0x14 ‖ identity ‖ note blind)`, at a payee that opted in ([notes](#notes-with-coins)) |

The ephemeral key at rotation index `i` is the BIP32 child `i` of that master
(`IDSeed::ephemeral_privkey`); the genesis key `P` is child 0. The whole key
schedule — and with it both keys a state carries — reconstructs from
`(seed, accumulator, index)`, and one seed bound at two accumulators has two
disjoint schedules, genesis key included, so a wallet never reuses a
published key as a later account's genesis key. The tags matter: salt,
address blinds and key-schedule master all hash the seed, and nothing else
keeps them apart.

**The identity hashes the genesis key in**, and the genesis relation checks
`identity = H_ID(anchor.root ‖ nf_cur ‖ salt ‖ anchor.n)` against the state
with hashing alone. That is what an identity needs: it fixes one first
nullifier, so two genesis states of one identity — which could both be
credited the same coin — share a key, and only one of them is ever finalised,
since the second spend of that key fails its exclusion range from the bound
root. No relation ties the key to a scalar derived from the id, so no
signing nonce is committed and every sigil is an ordinary BIP340 signature.

With the key hashed into the id, `P` could be a key already published before
the bound root — nothing forces the genesis key fresh. That is sound: every
sigil committing to a state of this identity postdates the bound root (the
commitment hashes the identity, which hashes the root), so the exclusion
range from that root still catches any second spend of the account, and a
publication under another identity can neither be ratcheted on here (its
commitment differs) nor credit this identity's coins. It is the same argument
the spec already relies on for every key after genesis, which the prover
draws freely. Only the holder of a key's secret can make it recur, and the only
account it can hurt is one spendable by that key; the wallet derives the
genesis key from the bound root so its own accounts never reuse one.

`Wallet::finalise` stores the sigil it signed, every transition is refused
until that sigil is ratcheted on, and a retry resends the stored sigil
(`Wallet::pending_transaction`) rather than signing again. The one way out is
proving the pending sigil **dead**: a lifetime range for its nullifier from
the sigil's own anchor to a root the validator attests shows it unpublished
since, and the range's two ends show the anchor at least `A` blocks behind
the tip, which every block from then on rejects.
`Wallet::abandon_dead_finalisation` checks both and drops the sigil. At most
one sigil under a key is ever alive, so two publications of one key — which
consensus could not stop if they arrived more than `B` blocks apart, and
which would leave the account unable to prove exclusion at its next spend —
cannot arise from the wallet's own retries.

The publication check refuses a publication more than `B` blocks after the
sigil's anchor, the account anchor its Exclude steps reached, while consensus
admits a sigil up to `A` blocks after its anchor. Recovery therefore depends on
**`A ≤ B`**: otherwise a late-landing sigil would be accepted but could never be
ratcheted, `abandon_dead_finalisation` would refuse it (`ExclusionRejected`),
and send, mint and receive would stay blocked on `PublicationPending`.
`WalletService::create` and `open` refuse a network whose `max_anchor_age`
exceeds its `uniqueness_window` (`Consensus::check_bounds`).
The wallet runs `Network::consensus`, this build's `CONSENSUS_VERSION` with
the configured `A` and `B`, and refuses a validator attestation, a vRPC or
archive proof, or a publisher status made under another
(`Error::OtherConsensus`; see
[Consensus version](consensus.md#consensus-version)).
Wallet construction from a keyfile also refuses a pending sigil whose prepare
proof names another state's key, commitment, anchor or pending tree, or does
not verify, and a keyfile whose finalisations are not one a ratchet.

A mint, a coin or a payment's coins whose save fails are undone in memory as
well (`WalletService::persist_or_restore`), so the wallet goes on from what a
reload would find and a retry makes the change once. A failed save does not
say what is in storage, so storage is read back first: the change is undone
only when storage holds another keyfile, and kept when it holds the change or
nothing is known of what it holds.

The service keeps what storage holds apart from the wallet in memory: the
**committed keyfile** (`Committed`), the bytes storage holds, and whether a save
that succeeded wrote them. A save that succeeds commits what it wrote; `open`
commits what it read. A save that returns an error says nothing of what storage
holds (a keyfile renamed into place whose directory could not be synced may not
be durable), so storage is read back after every one (`save_bytes`), and what it
holds, the keyfile just given, the one committed before, or another a reload
would open, is committed, not known durable. When it cannot be read, holds no
keyfile or one that is no wallet (read with the service's own prover, as the
backup reads the committed keyfile too), nothing is known committed: whatever reads the
committed keyfile waits for a save that succeeds. So the committed keyfile is
never a revision only memory has, nor one storage no longer holds, such as a
payment's coins a failed save unmade; memory can be ahead of it (a change kept
because storage could not be read back, or one not saved yet), never the other
way. Whatever waits for a durable save (an acceptance posted, a decline sent, a
courier entry deleted, a backup uploaded) compares the wallet with it
(`ensure_saved`): it goes
ahead at once when the wallet is the committed keyfile and a save wrote it,
saves that same keyfile again, with no new revision, when nothing changed but it
is not known durable (a keyfile `open` read, which such a save may have
written, or one read back after a save that failed), so a session that only
confirms it rewrites nothing another tab or process would read as newer, and
otherwise saves the wallet as a new revision; it goes ahead only once a save
succeeds. An entry a pull only lists, and skips for the session, waits for no
save of what storage already reads back. The backup uploads the committed
keyfile, never the wallet in memory, and only once a save is known to have
written it: it first saves what memory holds that the committed keyfile does
not, or that keyfile again when it is not known durable, and uploads nothing
when that save fails (**Backup and restore**).

`WalletService::publish` persists the signed sigil *before every submission attempt*,
including a retry after a failed save
(`crates/wallet/src/service.rs`). A failed submit leaves the account pending on that
sigil, and the next `publish` resends it unchanged; the publisher accepts the
same sigil again. Accepting answers with a **receipt**: the publisher's
signature over the sigil (`receipt_message`), promising it will be ingested,
or under validator sequencing the validator's, the validator being the
publisher there. `publish` requires the network's one publisher key, which
the wallet resolves from its trusted configuration once
(`Network::pinned_publisher`): the publisher key (`Network::publisher_key`,
`[publisher] pubkey`, `--publisher-key`) under L1 sequencing, the validator
key (`Network::validator`) under validator sequencing (`Network::consensus`,
`sequencing`, `--sequencing`), where a `publisher_key` may be left unset and,
if set, must equal the validator key (`Network::require_identity` refuses
any other). The same key derives the network identity and checks every
receipt, so nothing else in the wallet tells the modes apart for keys. It verifies the receipt against it and
the pending sigil, and keeps it with the pending sigil (`Pending::receipt`,
keyfile format 8). The payment is then **preconfirmed**: its admitting party promises inclusion,
but it is not yet in the ledger, and the account makes no other transition until it lands
and is ratcheted on. Frontends label a published payment preconfirmed only while
`WalletService::holds_receipt` is true. Under either sequencing, `ratchet` advances each payment's independent
`Transfer::confirmation` to `L2Confirmed`, and persists it, as soon as the publication proof matches the
exact pending sigil, verifies under a validator-attested root, and chains from
the sigil's anchor within its admissible interval: the spec's
[L2 confirmation](spec.md#confirmations-1). Their confirmation
becomes `Confirmed` when the ratchet completes. The wallet fetches that proof
only in `ratchet`, which goes straight on to the account transition, so
`L2Confirmed` is seen on its own only when that transition or its save fails;
otherwise a payment goes from `Published` to `Confirmed` in the one call. If
the save that records `L2Confirmed` fails, the mark is taken back in the
running wallet (unless storage, read back, holds it), so the next `ratchet`
records and saves it again. If the transition's own save fails, the running
wallet has already ratcheted and has nothing pending, so `ratchet` there has
nothing to retry: its next successful save stores the ratcheted state, and a
wallet reopened before that finds the payment `L2Confirmed` with its pending
sigil and ratchets again. A publication the proof services cannot yet chain
to the sigil's anchor leaves the payment `Published`. It also asks which DA transaction carried
the sigil in the authenticated block (`/publication/{nullifier}?root={root}`) and keeps it on each payment (`Transfer::txid`),
for the block-explorer link. Under validator sequencing the sigil's block
reaches the DA layer only after the ratchet, in a batch, so the lookup finds
nothing then, and a coin's proof usually arrives before its sender's block
is posted, so the lookup at receipt (by the coin's time, kept on the row as
`Transfer::anchor`) finds nothing either: `refresh_publications` and
`update_ledger_state` ask
again for up to four eligible unlinked publication keys per update, rotating
through settled sent payments (including failed courier handoffs) by nullifier
and received coins by time. Retry delays grow from 5, 10, 20, … seconds;
the attempt count saturates at twelve, after which the lookup is retried once
every six hours. A delayed posting can therefore still acquire its link.
Misses, unavailable indexes and ambiguous multi-transaction blocks all follow
this schedule. Cooling-down keys do not consume the four-key slot limit,
and linked transfers leave the lookup queue and delete their retry records.
Attempts and the next eligible time are saved with the cursor, surviving
reopen, another tab's updates, backup restore, and ledger-root changes.
A batch that only records unsuccessful attempts saves this local metadata
and increments its revision for backup ordering without marking a backup due.
A new publication link or a change to the account anchor or ledger state uses
the normal save and marks the backup due. An update that only skips
cooling-down keys does not save or bump revision. The native service has a
clock and the browser supplies one. Without
a clock, a previously untried key gets one attempt, then waits until a clock
is supplied rather than retrying on every update. The initial best-effort
ratchet/receive lookup is separate from this periodic schedule. Lookup failures
never affect the payment or its proofs: links are display metadata.
A vRPC index miss may mean the node started scanning late, so the archive is
also tried. Missing or unavailable indexes never clear a saved link.
Transaction links are convenience metadata, not evidence of finality. A saved
link can remain stale after a DA reorganisation; resolving current carriers is
the explorer's responsibility. These lookups do not change payment verification
or account state.
A ratchet that fails after recording `L2Confirmed` leaves that status and
the signed pending sigil intact. A manual `publish` preserves `L2Confirmed`
and settled or delivered statuses; the next `ratchet` finishes the job.
The SDK exposes the saved pending sigil's public nullifier independently of
transfer history (`WalletService::pending_nullifier`; `GlassWallet.pending_nullifier`).
Browser publication pauses use that key even for an imported CLI account whose
pending finalisation follows minting or receipt and has no outgoing transfers.
With a receipt in hand, every coin
the sigil finalises is handed over at once, **pending** the sigil
(`Wallet::pending_coin`: the prepare proof, the coin's opening in the pending
tree it states, the signed sigil and the receipt): `pay` delivers each new payment's to
its destination right after `publish`, `WalletService::deliver_pending` the
rest with a courier — best effort and kept out of `publish`, so a slow
courier never holds up a payment; `pay` calls it, the CLI's `publish` after
publishing, and the web wallet from its background cycle, retrying a payment
whose courier refused. A payment handed over pending is `Delivered`, and
stays so through the ratchet. If the sender stays online, it also sends the
coin again to the courier after ratcheting, with a prepare proof of its
finalisation (`f = true`, `Wallet::coin_proof`) that needs no publication, so
an offline recipient can later receive it without completing it itself.
`Transfer::proof_delivered` tracks that delivery separately: a pending handoff
does not set it. Failed uploads remain eligible after reopening. `deliver_completed` performs
this best-effort pass; `pay`, the CLI ratchet command, and the browser cycle
arrange post-ratchet delivery. The ratchet itself performs no courier uploads,
so deferred faucet callers retain control of delivery timing. Manual file or
download handoffs can be repeated with `deliver` after ratcheting. Both handoffs
may coexist at the courier, and so may repeats of one: each post is sealed
afresh, so the courier cannot tell it holds a copy. Replay checks by coin ID
credit only once.
Sweep success follows the persisted post-ratchet delivery state, so an earlier
failed pending upload cannot override a later successful upload.
`handoff_delivered` remembers the first successful handoff even if a later proof
upload fails; `PaymentDelivered` fires only on that first success.
Its independent `Transfer::confirmation` still progresses through `Published`,
`L2Confirmed` and `Confirmed`; handing over a coin does not confirm publication.
A failed pending delivery remains eligible for every `deliver_pending` call,
including after reopening, without waiting for the payer's ratchet.
Without a receipt (a sigil found already in the ledger) the coins wait for the
ratchet and go over with prepare proofs of their finalisation. On the receiving
side a courier pull, or a handoff by hand, checks a pending coin, the cheapest
check first: the receipt verifies under the network's publisher key
(`Network::pinned_publisher`: the pinned `publisher_key` under L1 sequencing,
the validator under validator sequencing), the coin is addressed to an issued
address (the mailbox's own, from a courier) and is new, it opens under the
pending tree its prepare proof states, and the prepare proof verifies and names
the sigil (`PendingCoin::verify`). The sigil's anchor must be attested: by the
validator, or, if it is out or does not have the root, by its signature a
service relays with its opening of the root. The prepare proof names the
anchor as a ledger pair whose signed root is the sigil's anchor, so the
anchor's block count needs no separate check. A pruned vRPC no longer opens a
root once it has left the current window, and the validator may be out, so
when the anchor is neither attested nor opened the wallet asks whether the
sigil has landed. If it has, the coin is completed from the publication, which
binds the anchor through the verified extension from it, and the coin is
credited at once with nothing kept pending or cached. A sigil that has not
landed still needs the attested anchor, and the handoff is refused until a
service gives it. The session cache holds the exact verified prepare proof by
sigil. Other coins from that finalisation reuse the proof check and each must
open under the verified pending root and count. A handoff on a cached sigil
with a different prepare proof is refused. The cache also remembers failure by
proof hash, so a failed proof leaves the genuine preparation eligible. It holds
the newest 256 verified preparations and 256 failed hashes. A coin handed over
whole — with its publication, or with a prepare proof of its finalisation — has
no receipt, so its recipient, newness and authenticated time are checked before
its check. An accepted
pending coin is kept in the keyfile (`Wallet::receive_pending`,
`WalletService::incoming`) and shown as preconfirmed until it can be credited.
An unknown endpoint or unavailable opening is deferred without being persisted
or marked seen, so the proof services can catch up.
Pending candidates are identified by coin seed and prepare statement,
not coin seed alone: a replacement handoff may coexist with the dead
candidate for that coin. Expiry removes only the exact sigil's candidates;
a completion refusal removes only that coin's prepared candidate. Successful
credit still removes all candidates for that seed and prevents replay.

The persisted incoming queue is bounded to 50 candidates, four per coin, and
256 KiB of encoded candidate data, including courier timestamps. Keyfiles and
backups are checked against the same bounds on opening. When the queue is full,
the service first tries to complete the offered handoff directly: an exact
publication under a validator-attested root and the same history checks used
for queued completion allow immediate credit without retaining a candidate.
This works for courier pulls and manual handoffs even when every retained
candidate belongs to an unrelated, still-live sigil. Invalid node evidence
leaves the offered handoff retryable and does not mark its mailbox entry seen.
An unlanded candidate is refused without evicting retained payments; courier
pulls count it as deferred and do not mark it seen, so a later pull retries once
it lands or capacity frees. An unlanded manual handoff reports `IncomingFull`
and can be retried.

While the receiving wallet's own sigil awaits its ratchet, courier pulls can
still retain pending candidates within these bounds and process requests.
Handoffs requiring a credit transition are counted deferred without being
marked seen, including landed overflow and coins handed over whole. They retry after
the ratchet; the signed pending state is never modified by the pull.
`glass wallet receive` reports that incoming credits are waiting for this
wallet's pending sigil and suggests `glass wallet ratchet`. Its deferred-entry
summary does not attribute all deferrals to proof services, and it does not
report an empty courier when entries were deferred. Incoming payment lines are
deduplicated by coin seed, while the wallet retains every prepared
candidate for verification.

A pending receipt that fails the pinned key returns `PendingReceiptRejected`,
with a diagnostic naming `publisher_key` for L1 sequencing and `validator` for
validator sequencing, where the validator is the publisher. Courier pulls count this intrinsic refusal as rejected
and mark it seen, while node-supplied proof failures remain retryable.

These are local resource limits, not proof of a pending payment's validity. Authenticated but unavailable history still
leaves retained candidates pending; an archive is needed beyond retention.
`WalletService::complete_incoming`, run at the end of every courier pull,
publication refresh and ledger-state update, looks each pending sigil up;
once it has landed
the wallet fetches the publication proof under a root the validator attests
and the prefix proof from the sigil's anchor to it, completes each coin
(`PendingCoin::complete`, then `SentCoin::check`, the spec's account coin) and
credits it as a coin handed over whole — the payer need not have ratcheted,
nor be online. Inclusion lookup starts strictly after the sigil's anchor.
The wallet authenticates the publication root and checks its append-only
extension from the anchor. Only a same-key publication in the next
`A` history blocks can complete or supersede the candidate; the wallet asks
for that extension proof bounded to `A` blocks, so a later occurrence of the
key is set aside without fetching a proof as long as the gap. To expire an
unpublished candidate, it verifies canonical absence from every block after
the sigil's anchor through the last admissible one, using historical evidence
even if the tip has moved on; the proof counts those blocks from the two
roots, so a vRPC that has pruned the anchor's own block still serves it.
Absence from more blocks than those, in a proof ending at a later tip, expires
the candidate too. When no usable publication is found the wallet still asks
for the expiry proof before deferring, and drops the coins only on verified
coverage. If the vRPC retains only a later recurrence, an archive can
recover an earlier publication or prove absence over the admissible interval.
Without either proof the candidate stays pending across reloads.
Crediting a landed coin needs no second attestation: the publication
root's attestation, verified when the publication was found, is carried into
crediting, and the wallet ties its own root to that one, advancing onto it or
showing that it already extends it. That holds for a landed coin credited past
a full queue as for one completed from the queue. A coin handed over whole has
no such attestation: the validator is asked to attest its time, or a current
root it attests that extends the time. The coin's time and the wallet's ledger
state may lie either way round, and the Receive relation merges them in the
order a prefix proof shows (`relations::Chain`): when the attested root is the
coin's time and the wallet holds a newer one, the proof runs from the time to
the wallet's ledger state (`Chain::Within`); otherwise from the wallet's ledger
state to the time (`Chain::Extends`). When they are the same ledger, a
published coin's proof is derived from its publication's block, that ledger's
newest, and a finalised coin's is asked of a service. Receiving a coin does
not move the wallet to the tip. The prefix proof is fetched once, so a service that goes out
between the check and the credit cannot leave the coin uncredited. The
sender's countdown to a
stale anchor asks for a proof of at most `A` blocks and reads a refusal as
stale, so the countdown itself never keeps `pay` from publishing again.
Publishing again with a stale anchor is not bounded the same way: replacing
the signed sigil needs the authenticated proof that it is dead and the
account's range proof to the new tip, and those grow with the history since
the account's anchor. The proof that it is dead is a range reaching `A` blocks
past the sigil's anchor, and the root it ends at is where the state is signed
again. A service behind the publisher that refused the sigil may have a range
too short to prove it dead, or one that proves it at a root the publisher
would refuse as stale in turn; one ahead of the publisher ends at a root the
publisher has not reached and would refuse until it has. So the layer asks
every service, verifying each range before weighing it, and the wallet asks
the publisher for the root it admits sigils against (`/status.root`). The
publisher takes its last `A` roots, its tip among them. Of the services'
ranges the wallet takes the furthest that proves the sigil dead and ends at a
root the publisher's extends by fewer than `A` blocks, by a verified
prefix proof. If none does, it asks for a range ending at the publisher's
root itself, with that root attested by the validator: by the signature the
service relays with the range, or by the validator directly if it relays none.
Here too one service's bad answer leaves the other's to be used. The publisher's root is
its word and only ever picks a root the validator attests; without it, or if
no such range is to be had, the furthest is taken. A range that does not
decode or verify costs its service's answer alone. The wallet catches up onto
the chosen root with Exclude and signs the state again over the lifetime range to that root
that it has just verified: asking for the range again could end at another
service's newer root, which the publisher may not have. The
replacement is saved only once signed, so the keyfile goes from the dead sigil
to its replacement with no unsigned state between, and a wallet reopened at
any point holds one or the other; if signing or the save fails, the wallet is
put back as the keyfile has it. The keyfile is read back to tell, since a save
can fail after writing: a replacement that reached it is kept and sent by the
next attempt. A caller that does not sign (a gift sweep)
still gets the state saved unsigned.
Every proof is fetched before the wallet changes: the sigil is
dropped and the root taken together, with no request between them, so a
caller that stops waiting leaves the wallet as its keyfile has it.

**Where proofs come from.** Every flow above, the sender's as much as the
receiver's, gets its proofs through one layer (`Proofs`, in
`crates/wallet/src/service/proofs.rs`), which asks the vRPC and then the
archive, if one is configured, for each kind of evidence: a current root, a
prefix proof, a range proof, a publication, an expiry proof. No flow
names a service. Each proof is verified by the wallet under a root the
validator attests, so its source never bears on whether it is believed; the
layer decides only what a service without a usable answer means, by one rule
for all of them:

- Evidence that passes the checks is used, whichever service it is from.
- A service that has none settles nothing while a more complete one is still
  to be asked. The archive's "none" is the last word; the vRPC's is only
  where no archive is configured.
- An answer that cannot be used yet (a proof under a root the validator has
  not attested, roots no service chains, roots a service reports further
  apart than the bound asked for) leaves the next service to be asked, and is
  what the flow is told if none does better, so the lookup is retried, not
  concluded.
- A service that is unreachable or answers a server error has said nothing.
  The next is asked, and the outage is the flow's error only if no more
  complete service answered after it.
- A wrong answer (one that does not decode, a proof that does not verify, a
  service on another consensus) takes nothing from what another service
  proves. The next is asked, and the wrong answer is the flow's error if no
  service has evidence, in place of "none".

An answer is checked before its service is the one chosen, for every kind of
evidence: a range proof for the nullifier and roots asked for, a prefix
proof for the two roots it was asked between, within the bound if one was
given. A service whose proof fails that check has answered wrongly, and the
next is asked.

Two things are settled in the layer because no flow can be left to work them
out alone. A current root is offered only together with the prefix proof
from the root the wallet holds, or as that root itself: services lag one another, a wallet that took a
root from the archive may be ahead of its vRPC, and a root behind the wallet's
is not one it can move onto, so the next service is asked. Each service names
its root in a response of fixed size (the vRPC's window probe, the archive's
`GET /tip`). And whether a sigil was published has three outcomes: found, not
there, and unknown, when the services that could say were out or had nothing
usable yet. The flow decides what it may do without knowing. `pay` sends a
saved sigil the publisher may never have taken again, since the same signed
sigil needs no proof to send; confirming a payment, replacing a signed sigil
and dropping a pending coin each still need verified evidence. While `pay`
waits for a sigil to land, a lookup the services were out for is asked again
until the caller's timeout, and the outage is the error only if it outlasts
the wait.

So a payment is made, published, ratcheted on, received and expired with
either service out or behind the other, and fails for retrying only when
neither can supply a proof. Creating an account is the one flow that asks the
vRPC alone: without the vRPC it creates the account offline.
The archive can fill retention gaps. Missing evidence leaves the candidate
pending. The payer re-signs and hands
the coins over again. Invalid node-supplied consistency or receiver-history
proofs leave pending coins retryable, including after reload; only failures
intrinsic to the coin consume it.
With the demo publisher key, whose secret is public, anyone can sign a
receipt, so a pending coin is as good as the publisher behind it. A `409 in-ledger` means the key is spent: `publish` fetches
the publication proof, under a root the validator attests, and when it shows this very sigil (landed after an
attempt whose answer was lost) proceeds without a receipt; when it shows
another sigil under the key within the authenticated interval — another copy
of the wallet, such as one restored from an older backup, published first —
the pending sigil can never land and
`publish` fails (`Error::SpentByAnotherCopy`); a vRPC that does not serve the
publication yet leaves the sigil pending (`Error::NotOnLedger`). A
`409 conflict` (a different sigil under the key, e.g. from an old keyfile) is
an error. `507 persistence-required` retains the signed pending transaction and
returns an operator-action error without automatic retries. The browser stores
a retry pause for that wallet, publisher and pending nullifier across tabs and
reopen, shows a persistent publication error, and offers an explicit retry of
the same pending transaction. It continues confirmed deliveries and backups;
ledger advancement and coin receipt remain guarded while publication is
pending. Gift claims stop their current polling loop on this refusal and keep recovery
state; saved claims are tried again when the app reopens, separately from the
main wallet's persisted publication pause.
`429 backlogged` leaves the sigil pending, and `pay` resends it
until its timeout, as it does after `Error::NotOnLedger`. The subsequent `ratchet` must still match the accepted
publication to the exact pending sigil.
Whatever a publisher answers a refusal with, the wallet's error keeps its
status and the first 200 characters of the body, control characters removed
(`rpc::service_text`), as the courier and bridge clients do; the codes a
refusal is told by (`in-ledger`, `conflict`, `persistence-required`) open the
body.
The publisher refuses a stale-anchored sigil at `submit`
(`SubmitError::StaleAnchor`, the same rule ingest applies, via
`Ledger::anchor_is_fresh`). On that answer `publish` proves the sigil
dead and proves the key absent from the account anchor through the authenticated
tip before discarding the old signed state and signing afresh. A root the publisher's
ledger has never had is a different answer (`SubmitError::UnknownAnchor`,
HTTP 503): the publisher is most likely behind the vRPC that signed it, so the
sigil stays pending and `publish` says to resend later. While it is
pending, `WalletService::ratchet` reports how many blocks the sigil can still
land in before its anchor goes stale.

A sigil can also die without the publisher ever saying so: it gave its
receipt and then lost the sigil, or the wallet stopped sending one it holds a
receipt for. Nothing resends a receipted sigil, so the stale answer would
never come, and the account would stay pending for good, with every send,
receipt and ledger update refused (`PublicationPending`). So `ratchet`
replaces such a sigil itself. The countdown uses the furthest available tip
from the vRPC and archive. Browser maintenance checks for inclusion without
replacing the sigil while a publication retry is paused. When the countdown
has reached zero, it asks the publisher for its consensus, afresh rather than
from an earlier answer in the session, then proves the
sigil dead exactly as `publish` does (`abandon_dead_finalisation`: the range
from the sigil's own anchor to a root the pinned validator attests, at least
`A` blocks on, and the key absent over the account's lifetime to that root),
signs the same state again at that root, saves it and submits it, and reports
`RatchetOutcome::Replaced` (`replaced: true` from the browser binding). The
countdown is a service's word and only prompts the attempt. Without the
evidence, or with the publisher out of reach, the signed sigil stays as it is
and the result is `NotLanded` with no blocks left; a replacement the
publisher then refuses is saved and pending, and that refusal is the error.
While the countdown is above zero the sigil is never replaced, and `publish`
resends its identical signed bytes. Both frontends get this through the calls
they already make: the browser wallet's cycle and the faucet call `ratchet`
whenever a sigil is pending, `wallet ratchet` is the CLI's, and a `pay` given
time to wait asks `ratchet` once before it waits, receipt or not. The waits
inside `pay`, `withdraw` and a gift sweep do not replace a sigil, since a gift
sweep signs only for the recipient it was prepared for; a sweep resumed with
its sigil dead still replaces it through `publish`, as before. No other path
re-signs a state, at any rotation index.

The keyfile (format-versioned; `Wallet::from_keyfile` refuses another
version) stores the seed, the BIP39 entropy it derives from, and the account
record: the committed `AccountRecord` whole, plus the wallet-only material
around it (rotation index, state blind, ID ledger, issued-address
counter, the pending sigil as prepared, the pending incoming coins, the
account proof, the transfer history, the plaintext received coins, sent coins
(batch by batch, each filler kept as its seed alone, since fillers differ only
in their seeds) and finalisations behind the record's tree roots, and a revision counting the saves). It keeps no prepare proof of a
finalised batch: `coin_proof` proves one from the current account for any
finalised coin. On load, `AccountState` rebuilds the active trees and checks
them against the account record. It also checks the coins of each finalised
batch against its committed root so they can be re-delivered under the
original publication. The active trees stay current with each transition.
Keys, salt and address blinds re-derive from the
seed, bound accumulator, and counters; pending state and coin witnesses do
not, and must be preserved. On disk, `FileStorage` writes a temporary file,
syncs it, and renames it over the keyfile, so a crash cannot leave a truncated
keyfile without its pending sigil; it holds an exclusive lock on
`<keyfile>.lock` while open, so two processes cannot save over each other. The
keyfile is **not encrypted**: the seed and the BIP39 entropy are stored in the
clear, protected by file permissions (the keyfile and its temporary file
are created mode 0600, in directories created 0700). The file has no
authentication of its own. Anyone who can read it owns the account,
so back it up to media with the same protection. The browser wallet stores the
same bytes as hex in the page's `localStorage`, readable by any script on the
origin. (The courier backup, below, is encrypted, but holds no seed.) A browser wallet holds a Web Lock for each call into it, and a tab first
opens the wallet again from a keyfile another tab saved since (kept in IndexedDB
as well, which every tab reads alike), so tabs share one wallet and none saves
over another's state, as the lock file ensures for processes. A payment or gift
is also refused if the wallet found under the lock is not the one it was asked
of ([the web app](../web/README.md)). The 12 words alone restore the wallet only through its backup
([Backup and restore](#backup-and-restore)): they cannot re-derive the ID
ledger the account binds. `Wallet::build` reconstructs identity and
keys, checks the tree roots, decides the account proof and opens its
commitment, and refuses a keyfile with other than one finalisation a ratchet,
a pending sigil whose prepare proof names another key, commitment, anchor or
pending tree than the stored state's or does not verify, and a pending
incoming coin that does not verify or is not addressed here. This field check does not itself verify the pending signature. `ratchet` later matches the
accepted publication against the pending sigil. Storing the
struct rather than the handful of
non-derivable fields keeps one field list instead of two as the state grows its
finalisation half.

**The ledger in those preimages is the history tree's `(root, n)`** — the
identity hashes the pair (`ID::ledger`), and the key schedule its signed root
`StateRoot::of(ledger)` (`ID::ledger_accumulator`); the network's genesis
ledger when no later one is supplied. The bound value has to keep its meaning
forever, and that ledger can: it is append-only, so "the bound ledger is a
prefix of the current one" stays provable by a prefix proof against any later
root, it is the ledger's own content commitment rather than a derived index,
and **every node shape serves it** — `Pruned` and `Archival` maintain the same
history tree and produce identical `StateRoot`s over the same history, which
the validator attests. The bound ledger is also where the account's anchor
starts: `genesis` checks the identity binds the anchor, and the anchor moves
only forward from it, by Exclude over tiles that show the genesis key absent,
so one identity cannot stand up two accounts, each proving exclusion only from
its own start.

Binding the accumulator is also what makes an identity **unique per point in the
chain** — the spec's requirement that an identity be unique with regard to a
block height/hash. The accumulator sits inside the account-id preimage, so one
seed at a different accumulator is a *different* identity, with a different
genesis key and first nullifier, rather than a second instantiation of one.
Reusing the same pair reproduces the same genesis nullifier, so duplicates
collapse at finalization and only one can ever spend.

**Addresses commit to the account ID; the mailbox key is the wallet's.**
Varying `i` gives diversified addresses with independent-looking keys and
blinds, all valid at once. The key and blind depend only on the seed and
index. Distinct accounts using the same seed and index therefore share `Q_i`
and `blind_i`. Their different account IDs give different addresses.
`Q_i` is bound to the address only by the signed request or card carrying
both, and names, with it, the address's courier mailbox. Anyone comparing the mailbox openings can link the addresses
by the repeated `Q_i`, while the blinded IDs still hide the account IDs.

For address recovery the keyfile stores the issued counter
(`addresses_issued`). The same seed, counter and ID accumulator restore
every issued address. An address is `H_bid(identity, blind_i)`. The receive
relation uses the blind as a witness and checks the commitment against
`AccountRecord.identity`. The CLI command
`wallet address --new` issues an address through `Wallet::new_address`.

A payee hands out an address inside a [payment request](protocol.md#payment-requests)
naming its own courier; the payer's sent `Transfer` keeps that courier, and
`WalletService::deliver` posts the coin there — pending, as soon as the
receipt is held (`pay` does so for its recipients right after publishing),
or as its proof once the account has ratcheted on the sigil. That courier is
the payee's choice and may never answer: a failed delivery marks the payment
`DeliveryFailed`; `deliver_pending` retries a pending coin's on its next
call, and the service does not retry a proof's on its own — the caller
delivers again (the web app's background cycle does so every cycle until it
lands; the faucet's separate delivery worker retries its finalised proofs)
or hands it over by hand. The payee
pulls its issued
addresses' mailboxes from its own courier — `receive(Origin::Courier)` lists
every issued address in one signed batch request (256 mailboxes at most per
request), since a request carries no expiry and a payment may arrive on an old
one. The courier answers each listing sealed to that address's mailbox key, and
every entry is an HPKE envelope the wallet opens under that address's mailbox key
(anonymously, or authenticated under a contact's card keys; see
[Contacts](#contacts-and-authenticated-messages)) into a
[courier message](spec.md#courier-messages) (`CourierMessage`): a handoff is
acted on, a request or introduction listed, a cancellation or contact update
applied, and any other kind or an envelope that does not open is refused. A pull
credits, keeps or refuses an entry, then deletes it from the courier once the
wallet is saved. Every entry takes one path (`take_entry`): the wallet acts on its
message in memory, saves what that produced unless storage is known to hold the
wallet as it is, and only after that save skips the entry for the session or
deletes it from the courier. A failed save is undone in memory
(`persist_or_restore`), or kept there unsaved when storage cannot be read back, and
either way the entry stays for a later pull, which saves the change even when
memory already has it: a pending coin, a request recorded, a cancellation or
decline, or a payer's card attached to a received coin is never skipped or deleted
for a change a reopen would not have. Acting on a message may save on its own (a
coin credited before the card that came with it is attached, a rotation completed
before a request is recorded): undoing a later failed save goes back only to the
last save that succeeded (`checkpoint`), never past it, so memory never holds less
than storage and a later save cannot overwrite a credit or rotation already saved.
An entry is skipped for the session by courier, mailbox and entry, since entries
are named by their envelope's digest: the same envelope held at two couriers is
taken at each, and its request records both places. Deferred entries stay, and so do the entries
of requests still open (see Contacts) and introductions, which the session keeps
only in memory until the user acts on them. An entry that fails for a reason of its own (a coin
that overflows the balance, an invalid sender coin, or junk) is counted
rejected and deleted, so one bad entry never blocks the entries after it.
Every deletion from a courier, of an entry taken or refused or of a settled
request's (see Contacts), goes through one helper (`delete_entry`) and waits
for storage to be known to hold the wallet as it is, saving it first (as the
same bytes, for a keyfile a session opened and has not changed): what made the
entry deletable may be
state a save that returned an error wrote, such as a public card's rotation
under which an introduction to the card it replaced is refused, and a reload
that loses that state must still find the entry. When that save fails, the
entry stays, skipped for the session, and a later session takes or refuses it
again. These entry-specific failures are classified explicitly. A failure of the
wallet's own services, storage or configuration ends the pull without consuming
the entry. This includes invalid history prefix proofs from a vRPC or
archive: neither a failed sender-anchor check nor a failed receiver-history
advance makes a valid payment invalid. Corrected proofs can credit it on the
next pull in the same session. A payment to a request without a
courier goes to a recipient-sealed file or download. The web app publishes
the payment first and prepares the sealed file for the share action in the
payment's history row. The CLI also accepts sealed handoff text, for example
from `deliver <id> -`. A sender can export a sealed handoff for a payment
the current wallet holds. Resolve handoffs from before version 19 on the
earlier deployment before cutover. A payer may also choose a file over the request's
courier: the payment's `courier` (where it delivers on its own) is then
empty, and `request_courier` keeps the request's for a later `deliver` that
names no destination.

**The accumulator is a creation lower bound, not a freshness requirement**, so
creating an account never needs connectivity. `Wallet::generate_at` binds the best root the
device knows; with none, `WalletService::create` binds the network's genesis root
(`Network::genesis`), a constant the wallet computes from its configured
consensus settings, DA marker and pinned keys
([network identity](consensus.md#network-identity)). Either way the account's
`ledger_state` starts at the bound root — the spec's Genesis constraint (set
`ledgerState` to the bound ledger) — and every later root must prove
itself an append-only successor by prefix proof; no wallet ever takes a
first root on trust. A stale root is sound — it only lengthens the genesis
lifetime-uniqueness range, and the genesis root gives the full-history range.
Consequently `next_nullifier()` is **stable from birth**: later anchoring
never moves it, so an address handed out at creation stays valid.

Keys follow the BIP32 rotation (child `index`), which the spec permits: it
requires each key to be unpredictable to others and never reused, not that it
be sampled. As with
everything PCD-shaped here, nothing *enforces* these derivations (`Sigil::verify`
only checks a signature by whatever key signed); this makes the data flow carry the
right witnesses for a real circuit.

## Gifts

A gift hands a coin to someone who has no wallet yet, or has one but no
address to give. It is an ordinary payment to a throwaway account, and a link
that carries the account's secret.

- `Gift::new_secret` makes a 16-byte secret (32 hex digits). The account is the
  one its 12 BIP39 words derive (`Wallet::from_mnemonic_with_window`, its
  proof made under the network's uniqueness window), bound to the
  network's genesis root so that the secret and the network's configuration
  derive it again (`Gift::from_secret`). The genesis root is particular to a
  network, so one secret names a different account, at a different address,
  on each. Its first
  address is the gift's address; the account's first spend therefore proves its
  key unspent over the whole history, a longer range than a wallet bound at a
  recent root needs.
- `WalletService::give(gift, courier, amount, ..)` checks that the gift secret derives its supplied address on the sender’s network before paying with `pay`:
  the coin goes to the courier, as it does for any payee (pending, right
  after the publisher's receipt, or as its proof), where the gift account
  pulls its address's mailbox. `gift_status` reports a pending coin `Ready`
  only once its exact sigil has a publication in its authenticated interval,
  and `sweep` reports `delivered` only once its own sigil landed, though it
  hands its coin over pending right after publishing. The caller makes and keeps the gift
  first, since a payment made but not confirmed published still belongs to that
  account. The browser saves the secret synchronously before paying and refuses
  to pay if that save fails. Once saved, the secret stays in Activity even if
  paying fails: a signed or submitted payment may exist despite an error, and
  a failed wallet-state read cannot prove otherwise. This can leave an
  unfunded gift entry, which the giver can remove explicitly. Each giver gift
  is stored separately (`glass_given_gift:<id>`, with a random record id),
  with the address its secret names on the network it was made on. The same
  secret names another address on every other network, so Activity offers a
  gift's link, and asks for its status, only while the stored address is the
  one the secret names on the active network. After a restart under another
  identity an earlier gift keeps its row, to be removed, without a link.
  Until the wallet's WASM has loaded the address cannot be derived, and the
  row of a record that carries one offers nothing: neither its link, which
  on another network would name an address nothing was paid to, nor Remove,
  which would delete the secret of a gift that may be this network's. A
  record saved before records carried the address gets one (a marker beside
  it, `:address`) once the active network has verified the gift was made
  there: the wallet open there, which is that network's, paid the address the
  secret names there, or the gift's claim is attested there. A coin
  waiting at the courier is not evidence: it is read before it is verified,
  and the address, once saved, hides the link for good on the network the
  gift was made on. Until then the record keeps its row without a link.
  status replies write only
  independent status markers, never a tab's cached list of secrets. Status
  markers advance monotonically even when replies arrive out of order.
  Older `glass_gifts` arrays remain readable without being rewritten. Their
  record ids are domain-separated SHA-256 digests of the gift secret, used only
  for local UI storage, so reordering or compacting an old array cannot move a
  removal or status marker to another gift. Old index-based markers are ignored:
  their gift can no longer be identified safely, so a previously hidden older
  row may reappear. New stable removal markers survive reorder and reload.
  A late status reply cannot recreate a removed gift.
- The giver sends the recipient the secret, in a link (the web app puts it in
  the URL fragment, never the query, so it reaches no server or log) or its
  QR.
- `WalletService::open_gift` derives the account from the secret (or opens its
  saved keyfile), and `sweep(to, ..)` pulls the coin from the courier, verifies
  it as `receive` does, and pays the whole balance to the request `to`, a fresh
  address of the recipient's wallet, which then receives it as any payment. A
  wallet that already exists is therefore never replaced: the gift comes
  into it as one more received coin, and one with no wallet makes one first.
  The browser's Activity page lets a giver confirm Take back for an unclaimed
  funded gift on its original network. It uses the same sweep, with the
  giver's open wallet as the destination. The first valid sweep settles the gift. The
  sweep is an ordinary payment, so it needs the publisher and lands as a sigil.
  Keep the gift account's storage until `sweep` reports it delivered: called
  again after an interruption, `sweep` finishes the payment already signed
  (ratchet a landed sigil, otherwise publish and wait, then deliver),
  resubmitting the identical saved sigil when the first submit never reached
  the publisher, and never signs the account's state twice. Recovery checks
  publication before resubmission: a sigil that already landed can still
  ratchet after its signing anchor expires. The same attested publication
  check distinguishes a losing signed copy from the winner even after expiry.
  If payment creation stopped before signing, an attested spent key also makes
  the unsigned losing copy terminal; a lifetime-proof failure alone does not.
  Once a sweep landed, its recovery needs the proof services and courier, but
  not a running publisher. The browser stops waiting after 15 minutes even if the service
  keeps reporting an unlanded sweep; opening the link again resumes the saved
  state. Recovery entries are kept separately per gift address, so completing
  one claim cannot erase another.
  On reload the browser resumes only pending entries whose stored address
  matches the gift secret on the active network. An older single-secret
  entry names no network, so it is resumed on whichever network the page
  runs, and never discarded short of a completed claim: it waits for a gift
  at the address its secret names there before any sweep account is made.
  When that wait runs out with the courier answering that nothing is there,
  the entry is set aside for that network (the time, under the address) and
  not resumed as the page opens for the next day; a courier that gave no
  answer sets nothing aside. After the day the address is looked at again,
  for a gift that landed late. Opening the gift's link tries it at once. An
  entry whose sweep has saved its account there is never set aside: that
  sweep found the gift, and every page opening resumes it.
  A claim takes its destination request before it waits for the gift, and
  the wallet that issued it can be replaced or removed meanwhile. A claim is
  the receiving wallet's that was open as it began (its view token,
  `web/client/src/wallet-view.js`): every turn of that wallet's it takes, the
  destination, the signature and the credit check, runs only while that wallet
  is still the one open, so a wallet another tab installs before the
  signature, another copy of the same seed included, stops the claim before
  any destination is chosen in it, and the gift stays saved for a claim begun
  in the wallet open then. The browser
  prepares the gift and checks its proofs before taking the receiving wallet's
  lock. Under that lock, it checks the destination against the current keyfile,
  signs the sweep and saves the pending sigil. Publication, ratcheting and
  delivery run after the lock is released. A new sweep can take a fresh address
  from the receiving wallet if it no longer holds the original request.
  An interrupted sweep with an unsigned outgoing payment still has a
  destination recorded in its keyfile. Before signing, the browser verifies
  that the current receiving wallet holds that address. If the address is
  missing, the gift stays saved until its receiving wallet is restored.
  A sweep whose signature was already saved resumes with its original
  destination and preserves the state needed for publication and delivery.
  The resume never signs (`WalletService::resume_sweep`, the browser's
  `sweep_gift`). If the saved signature's anchor has gone stale before a
  publisher took it, the resume proves it dead and drops it, as an ordinary
  payment's would be, but does not sign again: the sweep is left unsigned,
  its payment still naming its destination (`GiftSweepUnsigned`), and is
  prepared again, so the receiving wallet is checked under its lock before
  the new signature as before the first.
  Sweep requests explicitly name the network's default courier, even when the
  receiving wallet normally requests payment by file or uses another courier.
  A network with no default courier refuses a gift sweep before it starts.
  In the browser, delivery alone does not complete the claim: `sweep_gift`
  returns the sweep's coin identifier and retains its keyfile. The app pulls
  from the default courier, restoring the wallet's ordinary courier afterward,
  and checks that exact identifier in the destination's received history.
  Failed or deferred receipt keeps the claim pending across reloads; unrelated
  credits do not complete it. Only a verified credit clears the gift keyfile
  (`clear_gift`) and recovery entry and shows "Gift received". An exact credit
  already recorded by the background cycle or another tab also completes it.
  The claimed-status check runs under the gift lock so it cannot discard
  another tab's saved sweep while waiting for that credit. Terminal sweep
  errors cross the WASM boundary with a `giftCode` set from the service's
  `AlreadySwept` or `NothingToSweep` variant; courier-supplied error text can
  never select a terminal verdict or erase a pending claim.
  An account opened afresh whose first nullifier is in the ledger already was
  swept by another copy of it (a link opened twice, or in a second tab): `sweep`
  reports `AlreadySwept` before signing anything, so the caller drops the
  account's storage. If distinct copies signed different sweeps before either
  landed, the loser reports the same terminal verdict once verified
  publication shows another sigil spent its key under a validator-attested
  root. A queued
  `PublisherConflict` alone is not final and keeps signed recovery state. That
  verdict rests on a verified inclusion proof of the
  nullifier whose root the pinned validator attests, as everywhere else: a
  proof that is missing, invalid or unattested, and a failing lifetime-range
  proof, is an ordinary error to try again, and the account's storage and the
  caller's pending gift stay (a rogue vRPC cannot make a gift look swept).
- `WalletService::gift_status(network, transport, gift)` (with `Mock`; or
  `gift_status_with_prover`, decoding the mailbox as that prover's handoffs) says where a gift
  stands from the ledger and the courier alone, making no account and storing
  nothing: `Claimed` (the first nullifier is in the ledger, attested as
  above), else `Ready { amount }` (a coin for the gift's address waits in
  the courier's mailbox; the amount is what that coin states, verified only
  by the sweep, and anyone who can post to the mailbox can name another), else
  `NotReady`. Unrecognizable mailbox entries are skipped, as on a courier
  pull, so an opaque post cannot hide a readable gift proof behind it. A
  service that cannot be asked, or an unattested proof, remains an error.
  The web app asks it on the landing (below) and for the giver's rows.
- The web app does not make a wallet for a gift link by itself. Where the
  browser holds none it shows a landing first, with the choices "I have a wallet
  on this phone" (copy the link, open the wallet and paste it into Send, which
  sweeps it as opening the link does) and "Create a new wallet here", under a
  headline that names the amount once `gift_status` says `Ready`; a `Claimed`
  gift shows "This gift was already redeemed" and no choices, a `NotReady` one
  says to try again in a minute, with a retry. With a wallet in the browser a
  claimed gift is not swept, unless this browser's own sweep of it is still
  being delivered. Messengers
  often open links in their own in-app browser, whose storage is not the phone
  browser's: a wallet made there is easily lost with the gift in it, so a page
  that looks like one (a best-effort user-agent check) says so above the
  choices and offers Open in browser: an `intent://` link on Android; on iOS
  the `x-safari-https://` scheme (iOS 17+ opens Safari from many webviews),
  then, if the page is still showing, the share sheet with its Open in Safari,
  then, with no share sheet or a dismissed one, the link copied to paste.
  Making the wallet there is still allowed.
- The courier keeps the gift's proof for its TTL, 7 days. A gift not swept by
  then cannot be swept at all, and the coin is gone. The gift link holds the
  throwaway seed, so it derives the mailbox key that signs the mailbox reads
  and opens the sealed entries; a pull deletes the entry once the coin is
  saved, so a second copy of the account can no longer pull it and is handed the
  coin by hand (the giver's `handoff_for`) to race the first. Until then only whoever
  holds the link, the giver included, can take it back, by sweeping it into
  their own wallet: a giver who loses the link loses the coin.

**Treat a gift like cash.** The giver keeps the secret until the recipient
sweeps, so the giver can spend the coin again in that window, and the recipient
can lose the race; and anyone who reads the link (a messenger's server, a
shared screen) can sweep first, since the secret is the only thing that
authorises the account. The first sweep to land wins, and nothing in the
protocol shows who held the secret. The courier sees the gift account's
address and the size of its sealed proof, like any payee's. Send only small amounts
this way, and by a channel you trust.

## Contacts and authenticated messages

Contacts, cards and the authenticated courier messages are the spec's
[Contact cards](spec.md#mailbox-keys) and [Courier messages](spec.md#courier-messages);
the state is `crates/wallet/src/contacts.rs` (persisted in the keyfile and its
backup) and the flows are `WalletService`'s (`crates/wallet/src/service/contacts.rs`).

**State.** The keyfile holds the index of the **public card**, the contacts,
one record of each request a contact sent this wallet, and the tombstones settled
requests leave (see **Request records**). A contact has a name, its current
**card** and its earlier cards (the newest 16), the blind indices of this wallet's
own cards for it (the last is the one it knows), the requests sent it, the times
of the last update applied and of the last update sent, an optional courier for
this wallet's cards for it, the courier named by the card last sent it (`told`),
whether it is owed an update (`due`), the tombstones of requests it cancelled and
of the declines sent it whose records were dropped (the newest 64 of each), and
`pending` while it has not accepted. Each request sent to it also keeps its time
and its outcome (see Request outcomes). A card is a signed
any-amount request marked as a card (the request's type 9 record, see
[payment requests](protocol.md)), persisted as its bech32m text, and names no amount
or memo: a request that is not marked is refused as a card (`Error::NotACard`), in
an introduction, an update, a card carried with a payment or `add_contact`, by one
check (`card_refused`: this network, marked as a card, not a mailbox of the
wallet's own) wherever a contact is given or moves to a card. An any-amount
request with no memo names no more than a card, so without the mark a payer could
add a payee's request as a contact, and its requests, posted as introductions to
a mailbox that is not the payee's public card's, would never be read.

**Public card.** `public_card` signs an any-amount request on an issued address
the wallet marks as its public card, issuing one on first use;
`rotate_public_card` moves it to a fresh address. The old address stays issued, so
it is still collected, but it is no longer the public card: an introduction posted
to it is refused, unless it carries a request this wallet recorded under that
introduction's card (see **Request records**): such a request stays in that mailbox
until it is settled, and a later session finds it there again as the contact's. A
request it never took is refused there, though a contact's card authenticates it,
since that card's key may have leaked once the contact replaced it. The
introduction entries listed from it are dropped with it, with the requests only
they carried, and an introduction left with none goes; entries listed from cards
given with payments (below) stay, with their requests, since they are not listed
again in the session, also when the same card's introduction had entries on the
public card too.

**Introduction.** `add_contact(name, card)` issues a fresh address as this
wallet's card for the owner of a public card and records the contact, `pending`,
and sends nothing: a contact need not know it was added, and paying its card works
at once, as for any card (a pending contact's card takes anonymous payments, so no
attribution is sent). Alice makes herself known by asking: `send_contact_request`
to a pending contact posts an `Introduction { card, request, attribution }` to the
public card's mailbox, where `card` is her card for it, `request` the signed
request, and `attribution` her proof that she sent exactly these (below). Each
request made while the contact is still pending is posted so, and is recorded in
the contact's `requests` as for an accepted contact, so that its payment is found
and shown. The card and the request name the courier the cards for the contact name
then, recorded as the contact's `told`, so the acceptance and the payment posted
there are collected after that courier changes. Each request's address is also
collected at the courier that request names, and while the contact is pending the
wallet's card for it at the courier each request sent names, so a request sent
before a later one named another courier is still collected where it named. It is not sent again after acceptance. An `Introduction` with no
`request` is still read, but nothing in the wallet sends one.
`cancel_contact_request` fails with `Error::ContactPending` for a pending contact:
the public card takes introductions only, so the introduction cannot be withdrawn;
the user may cancel once the contact has accepted, and a late payment is still
collected.

**Introductions are encrypted and authenticated.** The message is sealed in base
mode to the public card, like any message on it, and `attribution` is an
HPKE-authenticated seal (purpose `2`, as handoff attribution) of the hash of the
wire-encoded card and request, made under the key of the card the introduction
carries. A pull opens it in base mode, then accepts the introduction only if the
attribution opens under that card's key, so nobody can post a request that carries
someone else's card, and replaying an observed envelope adds nothing (the
attribution is sealed to this wallet and inside the envelope). One that fails, is
unsigned, carries no card (a request not marked as one) or names no courier is
deleted unlisted as malformed. What the wallet can
conclude: the request comes from whoever holds the card it carries, and that the
card's holder chose to send it to this public card. It does not tell who that is: the card
is a bearer identity, not a name, and a user who accepts is choosing to trust that
card. The courier sees only the envelope.

A pull lists the introductions on the public card (`introductions`, session
memory, the newest 50; the entries stay at the courier until decided), grouping
those from one card address: each lists the requests they carried
(`Introduction::requests`), in the order the courier lists their entries, which
is the order they were posted, and each entry keeps the mailbox and courier it was
found at, so one card's introductions to the public card and to a card given with
a payment are each collected and deleted where they are. Its card is the one the
newest of them carried (by when the courier took it), which names the courier its
sender named last, and the acceptance goes to that courier. The newest is known:
a pending contact's introductions all go to the one card of this wallet's it
holds, at the courier that card names, and the courier gives each entry of a
mailbox a later time than those before it. Entries from one card in two mailboxes,
or at two couriers, can still share a second, though this wallet never posts so:
the one found last is then taken as the newest, and should the courier it names be
down while the other's works, the acceptance waits until a newer introduction
names another (see **Answering again**). Nothing a card no contact
holds sends is saved: anyone can post to the public card, and only accepting makes
its requests a contact's. Before acceptance they are not requests from a
contact. `accept_introduction(card, name)` issues a card for the introducer,
records the contact and each carried request as a request from it, with every
entry that carried it (see **Request records**), exactly as one that contact sent
authenticated, and seals the acceptance: a `ContactUpdate` to the card the
introduction carried, with the current time, authenticated under the key of the
card it was sent to (the public card's, or a shared card's), once for each mailbox
its entries were found in (a **variant** per mailbox). The introducer opens it only
under the card of this wallet's it holds, which its own introductions are posted to,
so the acceptance reaches it whichever mailbox a pull found first; a copy under
another card is left unopened at the introducer's courier until it expires. The
contact, its requests and the acceptance are saved in one save before
anything is sent, so the introducer never hears of an acceptance a reopen would
not have: a failed save sends nothing and leaves the introduction listed, or, when
the contact is kept in memory (storage holds it, or cannot be read back), the
acceptance waits for a later save that succeeds, since an acceptance goes out only
once storage is known to hold the contact it answers for, and a save that returned
an error is not known to, whatever storage reads back, nor is a keyfile a session
opened, which such a save may have written: a reopened wallet owing an acceptance
saves first, the same bytes when nothing changed, and posts it only once that
save succeeds. The acceptance is then
posted, each variant at that courier.

**Delivery state.** The acceptance is owed from accepting until the contact
**confirms** it, and the wallet tracks two milestones apart, saved with the
contact (`Contact::reply`). A variant is **posted** once a courier took it: the
wallet records that, and does not post it again unless a fresh introduction asks
for it (below). If the courier does not take it,
`send_replies` (run at the start of every courier pull) posts the same envelope
again until it does, which the introducer applies once (`reply_pending`: a variant
waits to be posted). The contact **confirms** the acceptance with any message
authenticated under its card that reaches a mailbox kept for it: a card of this
wallet's for it, or the mailbox of a request this wallet sent it, which it
learnt only from the acceptance or from a message authenticated under the card
the acceptance gave. Its first update, which accepting makes it owe, is one; a
request, a cancellation, a decline or a payment told who paid is another, so an
update that expired unread at the courier leaves the acceptance confirmed by
whatever the contact sends next. Taking such a message ends the owed acceptance,
every variant with it (`Contacts::heard_from`), whether or not the wallet knew a
post had succeeded, since a courier can store a post whose response is lost.
Until then every variant is kept, since the introducer may hold any of those
cards, and `acceptance_unconfirmed` is true: a payment names nobody to it
(**Names**). The introducer collects its card for this wallet at every courier it
named in an introduction while it waits (a later introduction can ask for a
variant again, below).

`add_contact`, like accepting, saves the address it issues and the contact in one save. The requests
can be paid or dismissed at once (accept and pay), or left to pay later (add
only), and the entries stay in their mailboxes until settled. A later pull finds them again in those entries: the same request
under the same card is the record's. A request not taken before is taken from an
introduction only on the public card, under the card accepted, and while that card
is still the contact's current one: once the contact has replaced it, the card's key
may have leaked, and only a request already recorded under it is found again;
anything else is refused as malformed. `dismiss_introduction(card, hashes)` deletes every entry
of the introduction, each in the mailbox it was found in, requests included, only when the
introduction carries exactly the requests `hashes` (those the caller showed the user; none for an
introduction with no request), checked in the same call that deletes the entries: a request that
arrived after the caller looked makes it return false and delete nothing, so a dismissal never takes
a request the user was not shown, and the caller shows the introduction again for a fresh decision.
Before anything is deleted, the requests it carried are recorded as dismissed from that
introduction (by its card's mailbox and each request's hash) and saved: another copy of the wallet
that still shows the introduction (another tab) reads the record once the save reaches it, pays
none of them from that listing (`Recipient::listed`), and lists none of them from that card again.
The record is the introduction's alone: the same request a contact sent, which the introducer
forwarded, stays open and payable from the contact's row. It holds once the introducer is
accepted, from a later introduction: the dismissed request arriving again from that card, in
another introduction or as the contact's own request to the card this wallet gave it (however
many cards the contact has moved on since: its first card's mailbox is kept for good), is not
listed as the new contact's either. A later copy of the wallet must keep every such record to
replace the backup (`preserves_requests`), as it keeps the tombstones.
The CLI's `contact introductions` lists each request's hash after the introduction's count, and
`contact dismiss <mailbox> [<hash>...]` names them, refusing with an error if the pull it makes
first found any other.
`dismiss_settled_introduction(card, hashes)` deletes the request entries only when the introduction
carries exactly the requests `hashes`, each paid by this wallet (its hash recorded as
paid, and a payment sent to its address and mailbox: `paid_introduced`) with every
payment to it confirmed (`settled_introduced`, which the wasm `introductions` lists
as each request's `settled` for front ends to decide when to ask), checked in the same call that deletes the entries, so a
request that arrived after the caller looked is never deleted unseen. Standalone contact invitations from the same card remain available to accept or dismiss. The introducer applies the update
as the contact's first update, which ends `pending`. The sender's card in an
introduction or update must be for this network and be neither an address of the
wallet's own nor another contact's. An introduction and an acceptance must also name
a courier, since they are posted there: `add_contact` and `accept_introduction`
refuse a card that names none (`Error::NoCourier`), and `add_contact` also refuses
when the card this wallet would send names none, before issuing an address;
`send_contact_request` to a pending contact likewise fails with `Error::NoCourier`
before issuing or sending anything when its card for the contact would name none
(the courier was cleared since). An
introduction received whose card names no courier is deleted unlisted, like a
malformed entry on the public card. A contact's card in an update may
name none: it means "pay me directly only, send me nothing". Requests,
cancellations and updates to such a contact fail with `Error::NoCourier` (the
update stays due), and a payment to it is handed over directly, by file or
download; a later update that names a courier restores messaging.

**Answering again.** A courier can lose an acceptance it took (an entry that
expires unread), and an introducer hearing nothing may name another courier in
its card for this wallet (its first one down, say) and introduce itself again
under the same card. So a fresh introduction (its entry not taken before) from
the card a contact was accepted from and still holds, while the acceptance is
unconfirmed, asks for the variant of the mailbox it was found in again: that
variant is sealed afresh, as an update carrying this wallet's current card for
the contact at a time later than any sent it, under the key of the card the
introduction was posted to, which is the one its sender opens, and posted again
at the courier that introduction names. Only that mailbox's variant is replaced,
or added if it had none: the others stay as they are, so an introduction at a
card given with a payment never discards the variant under the public card an
introducer holding that card can open. A fresh introduction is an entry the
variant does not answer yet: each variant keeps the entries of its mailbox it
answers, by courier and entry (at accepting, the introduction's entries found in
that mailbox, and after, each introduction that asked for it again), until
this wallet deletes it or a pull's listing of that mailbox at its courier, which
holds every entry kept there, no longer holds it (deleted, or expired unread).
Forgetting one is saved, also by a pull that takes nothing else, so a reopened
keyfile does not bring it back: a pull saves at its end whenever the wallet in
memory is not the keyfile storage is known to hold, so a forgetting, one a
deletion made (which saves nothing of its own) included, is saved by the pull
that made it, and one whose save failed by the next pull. Entries are told apart
by what they are, never by the time the courier lists them under, which depends
on the entries it still holds: one posted in the second of an answered entry
deleted since is listed no later than it. Nothing compares one mailbox's entries
with another's (a card given with a payment can be posted to at any time), nor
with this wallet's clock, which may be off the courier's. So nothing is held back for an
acceptance that may still be unread at the courier: the variant is posted
again, and the introducer, which applies one acceptance as its first update,
leaves the other unopened, since only its contact's current card opens an update
once that one applied. The pull that finds it saves that, and posts it at its
end. Once the contact confirmed the acceptance, an introduction asks for nothing;
nor does an entry found again in a later session (its deletion failed), which
its variant answers already. The contact's card stays the one accepted: an introduction
never sets it, and the contact's first update, which accepting makes it owe,
carries the courier it names now.

**Sharing a card with payments.** `set_share_card(true)` (off by default, kept
in the keyfile with the contacts) makes a payment to a payee that is no contact
carry a card of this wallet's for the payee, so the payee can add this wallet as a
contact from the received payment. `pay` issues a fresh address as that card
(before the payments are signed, so unmaking one does not unissue it), records its
index with the contacts, and keeps it as the transfer's `sender_card` with
`card_shared`. A contact that has not accepted yet gets a fresh card the same way;
an accepted contact gets nothing (`tell_sender` decides, as before).
`Recipient::attach_card` decides it for one payee instead of the setting:
`Some(true)` attaches as above, `Some(false)` attaches nothing, and `None`, which
the CLI passes, is the setting. `can_attach_card(recipient)` says whether a card
could go at all (no accepted contact as payee, one awaiting confirmation of this
wallet's acceptance included, and a courier for the card to name); front ends
offer the choice only where it holds, and send the choice they showed. A card
goes only with a coin handed over through a courier: a handoff file carries
none. A payment handed over by file (`Destination::Manual` or
`FileDownload`, or to a request naming no courier) that was to carry one,
reviewed or asked for with `Some(true)`, is refused before anything is made
(`Error::CardNeedsCourier`), and the setting gives such a payment none, so no
card is issued and recorded that the payee never gets; the wasm
`can_attach_card(request)` is false for a request naming no courier. A
payment may carry what its payer reviewed (`Recipient::expect`, a `Disclosure`:
`tell`, the contact told who paid as `attribution` named it with Tell on, or
`None` for an anonymous payment, and `attach_card`), which then decides whom it
tells and whether it carries a card, in place of `tell_sender` and `attach_card`.
`pay` decides both again under its lock, before any coin or card is made, and
refuses the whole payment with `Error::DisclosureChanged { index }` (the
recipient's place in the batch) where it can no longer do what was reviewed: a
contact to tell that `attribution` no longer names (another tab changed the
contact, or the acceptance is not confirmed yet), or a card where
`can_attach_card` no longer holds (another tab accepted the payee's introduction,
say). The payer then reviews it again. It never discloses more than was
reviewed: an anonymous payment stays anonymous, and one reviewed without a card
carries none, whatever the sharing setting. `None`, which the CLI passes, asks
for no check. The card for a
pending contact is not the one the wallet made for that contact: that card goes in
the contact's own introductions, and a payee that had added the wallet from it, and
been accepted, would take a later such introduction as a request from the contact
it added, and answer that contact rather than the pending one. A fresh card takes
introductions as the public card does: a payee that adds the payer from it asks
for a payment in an introduction posted there, and accepting it adds the payee as a
new contact beside any pending one, as when two wallets add each other from their
public cards. The card names the courier the cards name when it is issued (the
courier set for every contact, else the wallet's), which is recorded with its
index (`Contacts::shared`): its mailbox is collected there whatever courier is set
later, and every delivery and retry attaches the card naming that courier, so the
payee sees one card. Where the card would name no courier (the wallet has none for
its cards), nothing is attached and no address is issued, since nobody could be
added from such a card. The payer records no contact for the payee: its
only handle on the payee is the request or card it paid, which names no public
card, and a contact per payee would link them. A courier delivery, the pending
handoff and the later proof alike, sends a `CardedHandoff { handoff, card,
attribution }`, sealed in base mode to the payee's address, whose `attribution`
is an HPKE-authenticated seal (purpose `2`) under the card's key of the hash of
the handoff and the card. A direct file carries no card. The receiver checks the
attribution against the carried card in `open_entry`, and treats an unverified
message as a plain handoff, so nobody can attach a card to a payment that is not
authenticated under that card's key; the coin is credited either way. A verified
card for this network, marked as a card and naming a courier, and not one of the
wallet's own, is saved with the received transfer (`Transfer::payer_card`, also when it arrives with
a later handoff of a coin already credited), and `payer_card(transfer)` returns it.
The browser's `history` leaves it out (`payer_card: null`) once a contact holds that
card, current or earlier, so the app offers to add only a payer it does not know.
`add_contact(name, card)` takes it as it takes any public card: the payer's address
behind it takes introductions like a public card (`Contacts::shared`), so asking the
new contact reaches the payer as an introduction with the request, to accept or
dismiss as usual. It proves that the payer holds the card's key, not who the payer is.

**Opening entries.** A pull groups the issued addresses by the courier they are
collected at, cards kept for contacts first, so that an update is applied before
messages sealed under the card it brings. The mailboxes where contacts are told to
post (the public card, the cards kept for contacts, and the addresses of requests
sent to them) are collected where the cards name (a card given with a payment, at
the courier it named when given, above): the contact's own courier if one
was set for it, else the courier set for every contact
(`contacts_courier`, which the web app adds to the couriers it collects at, so a
restored browser finds it), else the wallet's; and also at the courier named by the
card last sent that contact (`told`: the introduction's card, the acceptance's, or
the last update's or new card), if that differs, since the contact posts there until
it applies a newer card. So an acceptance or payment posted to the courier an
introduction named is still collected after the wallet changed courier. A request's
own address is also collected at the courier the request names, whatever its state,
since a payment may be in flight there after a cancellation or decline; and while
the contact is pending, this wallet's card for it is also collected at the courier
each request sent it names, where the acceptance of the introduction carrying that
request is posted. A mailbox an open request was found in is also collected at the
courier it was found at (**Request records**). Each of these applies only to its
own mailbox: an older request's courier is not sent listings for the contact's
other addresses.
Any other
address is collected at the wallet's. Every issued address is also collected at
each **collection courier** (`set_collect_couriers`, session state; URLs a request
could not name are skipped): the web app sets the couriers it has used and lets one
`receive` pull them all, rather than changing the wallet's own courier per pull,
which would make the cards and requests sent meanwhile name whatever courier was
set last. The wallet's own courier is not needed to pull when some group is
collected anywhere (`MissingConfig` only when there is none, and only after the
acceptances owed again and the settled requests' entries are dealt with, which
may name couriers no mailbox is collected at any more). A courier whose list
or fetch fails does not end the pull: the other couriers are pulled, and the
receipts name the failed ones (`Receipts::unreachable`; the CLI warns); an error is
returned only when every courier failed.

A pull tries base mode first. A handoff always opens with the receiving address
key. With opt-in attribution (`Recipient::tell_sender`, `glass wallet pay --tell`),
the base envelope also carries a separate HPKE-authenticated commitment to the
handoff. The receiving wallet checks it under the card keys of the one contact
this mailbox is kept for, current first. While a rotation is pending, payments
use the last card the peer acknowledged. The sender's card index is recorded
on the payment (`Transfer::sender_card`) for delivery retries. Missing or unverifiable
attribution leaves the handoff anonymous, and it still has to pass the coin
checks.

Introductions arrive in base mode on the public card, with their own attribution (above). Requests, cancellations,
declines, updates and rotation acknowledgements arrive in authenticated mode under the
contact's current key. The previous key may authenticate an exact replay of the
last applied rotation, solely to get another acknowledgement. Other unopenable
messages on contact mailboxes are kept for another pull, since a newer key may
still be learned. Unsupported and unopenable entries on other mailboxes are
discarded.

**Requests.** `send_contact_request(contact, amount, memo)` signs a request on a
fresh address naming the courier this wallet's cards for that contact name, and
keeps it with the contact (to a pending contact it travels in an introduction,
above): its address counts as one of the wallet's cards for
the contact, so the receiver can verify the payer's optional attribution. The recipient
records it as from the contact whose key authenticated it (`requests`,
`Requested::from`); one request posted by two contacts is recorded for each. Paying
a request and `dismiss_request(hash)` settle every contact's record of it, saved
with the payment, so an unmade payment unmakes the settlement; one no contact sent
leaves a tombstone. A cancellation settles that contact's record only, so no
contact can cancel another's. Either deletes the request's entries from the
courier, each in the mailbox it was found in, but a payment does so only once it
can no longer be unmade, so an unmade payment leaves the request listed and at the
courier, and any settlement only once storage is known to hold it (`forget_requests`
saves first, and deletes nothing when that save fails): a dismissal whose save
fails is undone, or kept here unsaved when storage cannot be read back, and either
way its entries stay until a save holds it, so a reopened wallet that lists the
request open still finds them. An entry leaves the record only once it is gone:
deleted, or answered as absent (a courier deletes an absent entry all the same,
and `404` or `410` says it is gone). One whose deletion fails stays recorded, with
the courier it was found at, which may be the only route left to it (a retired
public card is collected there only while a request found in it is open), and a
later pull tries it again, in this session or a reopened one, also one that finds
no mailbox to collect (the courier set to none, the collection couriers dropped)
and ends in `MissingConfig`; past one failure at a courier, its other entries wait
for the next pull. A courier that never answers again keeps those records, and is
tried by each pull. The records the deletions leave, without those entries, are
saved at the end of the pull that made them, also one that takes nothing else or
ends in `MissingConfig` (a failed save is the pull's error, and the next pull
saves them); deletions made outside a pull (a dismissal owing no decline, a
payment) are saved with the wallet's next change or by the next pull. Until then
a reopened wallet still records those entries, and its next pull finds them gone;
a backup saves them before it uploads, so it is the keyfile the next session
opens and uploads over. A settled request that arrives again, in this or a later session, is
deleted unlisted. A request with the same terms and a new nonce has another hash
and is listed again.

**Request records.** Each request a contact sends this wallet has one record,
named by the request hash and the contact that sent it (`RequestId`, shown as the
hash in hex, a dash and the contact id): the hash names what is paid, and the
contact who asked. The same signed request sent by two contacts is two records,
each that contact's: a contact passing on an invoice establishes that it asked,
and the signed invoice alone says where the money goes. A record holds the signed
request, the mailbox of the card it was authenticated under (the contact's card
for a request sent to a contact mailbox, the introduction's for one carried in an
introduction), every arrival it was found at (courier, blind index of the mailbox
and entry), when it was received, its state and when that last changed,
whether a decline of it is owed, and whether it is contested: another contact
sent a request to the same mailbox while a record to it was kept (see
**Names**). The records are kept in the keyfile and the
backup, and the rest is derived from them: `requests` lists the open ones,
`received_requests` all of them (the history, below), the records and the
tombstones settled ones leave say whether an arriving request is ignored, the
records say which declines are owed, and each mailbox an open request was found in is also collected
at the courier it was found at, whatever the mailbox is now (a retired public card
included) and whatever courier the wallet uses since. The same request carried
again under the card it was recorded under, in any of the wallet's mailboxes, is
that record found again and adds an arrival, whatever cards the contact holds
since; the same request under another card is that card's holder's, or a
stranger's introduction.

**Bounds.** An open record is never dropped, nor one whose decline is still owed,
nor a settled one with an entry not yet deleted (where those entries are is known
only from the record, so it stays until each deletion has succeeded, however old):
an open request is listed and payable across reopens however many others arrive,
whatever the courier still holds. Past 100 settled records the oldest settled one
is dropped and leaves a tombstone: its hash among the wallet's tombstones (the
newest 4096, 128 KiB of the 1 MiB a backup may hold) when this wallet paid or
dismissed it, or among the contact's own (the newest 64 per contact) when the
contact cancelled it, which covers that contact's requests only, so one contact's
cancellations push out no other's and none of the wallet's. One dismissed whose
decline was sent also leaves its hash among the contact's declines (the newest 64
per contact), so a later copy still shows that decline was sent (see **Backups**).
A cancellation of a
request not listed yet leaves the contact a tombstone too. A request whose record
or tombstone says it is settled is deleted unlisted if it arrives again. The
remaining case: a request this wallet paid or dismissed more than 4096 paid or
dismissed requests ago, posted again by a contact, is listed again as open, and a
copy that dropped such a tombstone cannot replace a backup that still holds it
(see **Backups**). A contact can keep any number of requests open; dismissing them
is the user's.

**Request outcomes.** Tombstones decide what is ignored; outcomes decide what
the history shows, and are kept in the keyfile and the backup. Each request sent
to a contact (`sent_requests`, with the contact) has a time and a state: `Open`,
`Paid` once a coin to its address is credited (checked at the end of each pull and
credit, and it overrides any other state, since the coin arrived; a handoff still
pending its sigil's publication does not count, since it may yet be dropped on an
expired anchor and `Paid` is final), `Declined` when the contact sends a decline, and `Cancelled` when this
wallet cancels it (`cancel_contact_request`). Each request a contact sent this
wallet (`received_requests`: its record, with the hash, contact, signed request and
so the address it pays and the mailbox a payment of it goes to, amount and memo, time received, state, time of the last
change; every open one and the newest 100 settled, above) is `Open`, `Paid` by this
wallet, `Dismissed` by it, or `Cancelled` by the contact. Only an open request moves
to `Declined`, `Cancelled` or `Dismissed`, so a replayed message changes nothing;
a payment settles any. A payment unmade as interrupted puts the records back as
they were before it (`PaymentAttempt`), with the tombstones. The wallet's own QR
requests (`new_request`) are not tracked by the wallet: the web app keeps its own
list. How one stands is the wallet's to say all the same: `request_status(request)`
(wasm `request_status`) reads the history for the coins received at its address,
credited by a verified proof (`received`, and each as `payments`), and those
handed over pending their sigil (`pending`, announced and not yet received), and
calls it `Open`, `PartlyPaid` or `Paid` by the confirmed payments alone (anything
received pays a request of any amount; nothing received is `Open`, a request
for zero included). A coin waiting under more than one sigil candidate counts
once in `pending`. A request issued again at the same address
shares its payments. The web app shows that, not a sum it keeps: a wallet restored
from an older backup, whose history lacks a payment, shows the request as that
history has it.

**Declines.** `dismiss_request(hash)` on a request open for one or more contacts
also owes each of them a decline, and sends it at once, authenticated like a
cancellation, to the contact's current card. If it cannot be sent, the dismissal
stands and the decline stays owed, saved with the record, which is not dropped
until it is sent, and `send_declines` (run at the start of every courier pull, like
due updates) retries it. No decline is sent before storage is known to hold the
dismissal owing it: `send_declines` saves first and sends nothing when that save
fails, so a contact is never told of a dismissal a reopen would not have. The CLI's `request list` and `request dismiss` pull the
courier first, but a failed pull is a warning on stderr, not an error: they go on
with the requests the keyfile holds, so an open request is still listed and can be
dismissed during an outage, and `request dismiss` says on stderr when the decline
stays owed for a later pull. The requester
accepts a decline only when authenticated under the contact's current card and
only for a request it sent that contact: a decline of an unknown hash, or of a
request sent to another contact, is ignored. A decline of a request that is paid
or cancelled changes nothing.

**Contact updates.** An update carries the sender's card for the recipient, with
its courier, and a time in seconds: the clock, or one second past the last update
sent to that contact if the clock has not advanced, so times strictly increase.
The recipient applies it only if its time is later than that of the last it
applied: a replay or a delayed older update does nothing. A card at the address of
the current one only changes its courier; another becomes current and the old one
is kept as an earlier card. `set_contacts_courier(contact, courier)` changes the
courier this wallet's cards for one contact, or for all (also the wallet's own),
name, and tells each in an update that keeps the card; cards given earlier at a
courier the wallet left are no longer collected there. Setting none for all
contacts (`None`, `None`) clears the contacts' courier and the wallet's own, and
tells each that it takes payments directly only. A URL that is not a courier URL
(`is_courier_url`: lowercase, no default port, https or loopback http) is refused,
here and by `set_courier`. A failure to send an update is not an error: the
contact stays due and is sent it by a later pull; only invalid input or a failure
to save is returned. The courier set for all
contacts is kept with them, so a card sent while the wallet collects at another
courier (`set_collect_couriers`, as the web app does for each courier it uses) still
names it, and so does a request sent to a contact. `new_contact_card(contact)`
issues a fresh address for it on the user's request. Both parties need a courier.
Before posting, the wallet durably saves the new mailbox and the exact update
encrypted under the previous card key. A pull retries that envelope until the
new mailbox receives a matching acknowledgement or any other message authenticated
by the peer (an update, a request, a cancellation, a decline, a payment told who
paid), which only a peer holding the new card can send there: also one that
learnt it from an acceptance answered again (**Answering again**), which carries
this wallet's current card, and whose first update then finishes the rotation.
Calling `new_contact_card` again while one is pending
retries the same rotation and issues no further card: a pending rotation is not
abandoned or replaced. Until it is acknowledged, the wallet seals its requests,
cancellations and updates under the new card, which the peer opens once it has
applied the rotation. A peer that can never open the update, such as one
restored from a backup older than the card being replaced, leaves the rotation
pending; the way out is a fresh introduction, which starts a new contact. An
introduction to a public card an existing contact already holds is refused
(`AlreadyContact`), so it goes in the direction not used the first time, or to
a public card rotated since. The rotating wallet keeps polling the previously
advertised courier and the couriers announced during the pending rotation.
It can tell the peer about a replacement courier while waiting for confirmation.
After reopening a keyfile, the wallet confirms the durability of saved rotation
state before first posting or acknowledging a rotation, and before deleting the
acknowledgement of a rotation the keyfile already records as completed. The same
holds before sending any message to a contact whose rotation is pending here or
whose rotated card this wallet applied: the peer takes any message at its new
card as an acknowledgement, so it must not go out ahead
of the save. That is one save per session, made only when such a step happens;
a completed rotation of this wallet's own card costs other messages nothing. The receiver saves a
new card before acknowledging it. Later exact replays in the same session can be
acknowledged at the current courier without another write.

Courier-only updates have no peer acknowledgement. During a rotation, an
acknowledgement for the card can end collection at the old courier before the
peer reads a later courier update. The peer can still send payments to that old
courier until it reads the update. Keeping the old courier as a collection
courier lets the wallet continue to receive those payments.

Courier updates are tracked per contact. A restore marks every contact due.
Setting a courier marks the contacts affected by the change. When a contact
accepts, the wallet marks it due so it learns any courier change made in the
meantime. A pull first sends the updates that are due
(`send_contact_updates`, to the due contacts only): a send clears its contact's
flag, and a failure leaves only that contact due and does not stop the pull.

**Restore.** The keyfile and backup hold the issued count and which addresses are
the public card and each contact's cards. A backup older than a rotation can
leave the wallet unable to authenticate contact control messages until the
contact accepts a fresh introduction. A restore counts two more addresses as
issued than the backup does, so it collects the mailboxes of indices `0` to
`n + 1`, and marks every contact due an update. The wallet polls these two
lookahead mailboxes at the default courier and at the wallet's own contact
courier routes recorded in the backup. It keeps that routing across keyfile
reopens and later restores. A handoff can open when the backup predates the
mailbox's contact assignment, though its attribution is then unavailable.
A card revealed beyond the lookahead before the next upload is not collected
after a restore. The wallet has no deposit addresses, so none are excluded from
collection ([status](status.md)).

**Names.** The name shown for a request or payer is the contact whose card key
authenticated the message. A name is the user's own note and decides nothing else.
A payment told who paid (`tell_sender`) is authenticated under this wallet's card
for the contact `attribution(recipient)` names: the contact whose card it pays, or
the one contact that sent a request to its mailbox (never by its address `b`
alone, which anyone can pair with a mailbox of their own); none, so the payment goes
anonymously, when that contact has not accepted, or when it has not confirmed this
wallet's acceptance (`acceptance_unconfirmed`: it may not hold this wallet's card
yet, whether or not a courier took the acceptance; **Delivery state**), or when
several contacts sent requests to that mailbox, since a request says where
the money goes and who asked, not whose mailbox it is, and only that mailbox's
holder can recognise this wallet's card. That several did is kept with the records
(`ReceivedRequest::contested`): a record to a mailbox another contact's kept
record is to is contested, and so are they and every later record to it while
one is kept, so dropping one contact's record from the history (above) does not
make another look like the only one that asked, and a backup copy cannot drop
the flag either (see **Backups**). Once every record to a
mailbox is dropped, nothing of it is kept, as if none had arrived. A front end
names that contact when offering to tell, and offers nothing when there is none.
Each payment records the contact it went to (`Transfer::payee`), decided when
it is made by the same rule without the acceptance conditions: the contact whose
card it pays, current or earlier, else the one contact that sent a request to
its mailbox, a pending contact too, and nobody where several did (`contested`).
It is kept, not decided again: anyone can later send a request naming a mailbox
paid before (a contact passing on another's invoice), which makes its records
contested or names the forwarder there, and the payment still names whom it
paid. `payee(transfer)` gives that contact, else the contact holding the paid
mailbox as a card (one added since); front ends name a past payment and label
it with the requests it paid by it, never by the requests to its mailbox now;
`glass wallet history` prints it (`to contact <name> (<id>)`). Before a payment
is made, `payee_at(recipient)` names its payee by the same rule, which a front
end shows on the payment, and `attribution` names that contact or nobody. A
payee says who asked, not whose mailbox it is, so it is not whom to pay again:
`pay_again_to(transfer)` is the contact holding the paid mailbox as a card,
current or earlier, whose current card a front end pays again, and nobody for a
payment of a request, a contact's own or a stranger's invoice a contact passed
on, whomever it is named for. A card is shared with the payment (above) unless an accepted
contact is among those the recipient belongs to.
A handoff credited at once reports the contact (`Received::from`); one kept pending
and credited later does not yet. A signed request can still be posted again by
anyone who has it, which its record, or the tombstone a dropped one leaves, handles
once the wallet has dealt with it.
Listing a request or introduction changes no account state, so they are listed while
a finalisation awaits its ratchet, while the same pull defers its credits.

**Clock.** Mailbox signatures and update times use the platform clock: the
system's on native builds, the browser's (`Date.now`) in wasm.

The browser calls (`crates/wallet-wasm`): `public_card`, `rotate_public_card`,
`add_contact(name, card)`, `contacts`, `rename_contact`, `introductions`,
`accept_introduction(address, name)`, `dismiss_introduction(address, hashes)`,
`dismiss_settled_introduction(address, hashes)`,
`send_contact_request(id, amount, memo)`, `cancel_contact_request(id, hash)`,
`requests` (each with `id`, `hash`, `from`, `from_name`, `contested`: `id`
names who asked for what, the request hash and the contact, so one request two
contacts sent is two entries with one `hash`; `contested` is the record's flag,
see **Names**), `dismiss_request(hash)`, `sent_requests` and
`received_requests` (the outcomes above, each received one with its `id` and
`contested`),
`payee(request)` (the contact a payment to it goes to, `payee_at`,
`{ contact, name }`, or `null`) and `attribution(request)` (the contact a
payment to it tells who paid, `{ contact, name }`, or `null`; see **Names**),
`history` (each sent payment's `payee`, the contact `payee(transfer)` names, and
`pay_again_to`, the contact `pay_again_to(transfer)` names, or `null`),
`set_contacts_courier(id, courier)`, `new_contact_card(id)`, and `pay` with
`tell_sender`, `disclosure` (`{ tell, attach }`, `Recipient::expect`; a refusal
carries `disclosureChanged` and `disclosureIndex`) and `require_unpaid` (a refusal
carries `requestAlreadySettled`), `can_attach_card(request)` and
`request_status(request)`.


## Notes with coins

A payer may send its payee a **note** with a coin (`Recipient::note`): at
most 2048 bytes, opaque to the wallet, what a service paid this way needs to
know about the payment. It is sealed with the coin in every handoff of it,
pending and completed (`CourierMessage::NotedHandoff`), and kept with the coin
on both sides (`Wallet::note`). A note goes only in an anonymous handoff
through a courier with no card, and a noted coin is never handed over as a
file, which carries no note. This is judged by what the payment would
disclose: a reviewed disclosure (`Recipient::expect`) stands in for
`tell_sender` and `attach_card`, so a noted payment that would tell its
sender or carry a card, asked for or reviewed, is refused whole before
anything is made (`Error::InvalidNote`), never sent without the card or with
the note in an authenticated handoff. The sharing setting alone
(`attach_card: None`) gives a noted payment no card.

**Note-derived recipients.** A plain request is paid at its own address, note
or not, and nothing binds the note to the coin. A payee can opt an address in
to binding them: `WalletService::new_noted_request` issues a fresh address,
marks its mailbox as one that takes note-derived coins
(`Wallet::accept_noted_at`, saved before the request is handed out) and signs
a request that carries the account's identity
(`Wallet::signed_noted_request`, [type 15](protocol.md#payment-requests)). A
coin paid to such a request with a note pays the address that exact note
derives under that identity, `Address::of_note(identity, note)`
([derivation](protocol.md#note-derived-addresses)), and its handoff, with the
note, still goes to the request's mailbox. Only the payee can open the address,
and only with those bytes. The coin format, its seed and the receive
relation are unchanged.

**What a payee accepts.** A coin that arrives in a mailbox is taken if it
pays that mailbox's own address, and one handed over with no mailbox if it
pays an address the wallet issued, as for any coin (`check_payee`). A mailbox
that takes note-derived coins also takes a coin whose recipient the note it
came with opens under this account's identity, and nothing else: a coin to
another issued address of the same wallet is refused there, whatever note
comes with it, so it is neither credited nor counted toward that address's
request through a mailbox not its own. No other
mailbox takes one, whatever note comes with it (`WrongRecipient`; a noted
handoff of one is left on the courier, below). If any mailbox
took note-derived coins, someone who knows the published identity could post
one to another mailbox they suspect is this account's and learn from whether
it was taken that both belong to one account. The recipient decides which
note is the coin's: the one that opens its recipient. A note that does not, even
one changed in a single byte, is not that coin's note, and the handoff is
refused. For a coin paid to an issued address the note is uncommitted. A proof
that comes with none keeps the note its pending candidates agree on. The
candidates that decide are those of the same coin, at the same index of its
sender's sent coins, taken under the finalisation the proof is from, as they
are of the very sigil it proves; with none there, every candidate of that
coin at that index, under whichever finalisation of the sender it came (a
proof from a later one holds the coin at that index under a longer root).
They agree when all carry the same note, a candidate with none counting as
one that disagrees; otherwise the coin is credited with no note. The same pending handoff that arrives again with a
note, when the candidate was taken without one, gives the candidate that
note (`Wallet::receive_pending_with_note`), since a coin to an issued address
may come first without its note and the note may be all a service paid this
way has to go by (a refund request, say). That is saved before the entry is
deleted: a save that fails leaves the entry for the next pull, and a note
the incoming bounds have no room for is deferred as a coin they have no room
for is, its entry kept. A candidate held with a note keeps it against
another, so a duplicate never changes which note a coin is credited with. A
handoff given by hand or as a file carries no note.

A pending note-derived coin is kept with its note and the issued index of
the mailbox that took it (`IncomingCoin::noted_at`). Every place that takes
a coin in uses one opening rule (`Wallet::opening_blind`): pending intake, both
credit paths, and the check of every pending coin when a keyfile or backup is
opened. Without a kept mailbox index, only an issued address opens, under its
seed-derived blind. With one, only the address the kept note derives opens,
under the note blind, where that mailbox takes such coins; never an issued
address, so a coin to one is never kept as note-derived. A keyfile whose
pending coin no longer opens so, or that keeps a mailbox index without a
note, is refused. No blind is stored.
A proof of that coin that arrives later, with no note or in a file, inherits
the acceptance from the kept candidate whose note opens it
(`Wallet::saved_noted`): at a mailbox, only a candidate that mailbox took. A
proof handed over with no mailbox and no such candidate is refused: no
explicit receive context takes a note-derived coin by hand. A handoff, pending
or completed, that arrives at an opted-in mailbox with no note of its own, for
an address other than the mailbox's, with no kept candidate, is not taken: it
is refused and its entry deleted. The payer sends the note with every handoff
of a noted coin (`CourierMessage::NotedHandoff`, for the pending coin and for
its completed proof alike), so that handoff alone credits it.

**Kept proofs.** A completed proof that comes without its note, followed by
the pending handoff that brings it, would otherwise leave the pending coin to
be completed from the ledger's history, which may be pruned with no archive
to serve it, though the wallet was handed all it needs. So a completed proof
an opted-in mailbox refuses is refused and its entry deleted all the same, but
the wallet may keep the proof itself (`Wallet::kept_proofs`, in the keyfile and
the backup): if it passes every check a credit makes but the opening (the coin
is neither credited nor kept already, the proof is of the network's window and
not one that failed before, its time is a root the validator attests or one
such a root extends, and it checks). A proof whose time cannot be placed
now (the proof services out, the anchor not attested yet) is not kept: leaving
its entry on the courier to be tried again would make what becomes of the
entry depend on the ledger services. At most `KEPT_PROOFS` (8) are kept, one
per coin, in at most `KEPT_PROOF_BYTES` (128 KiB) encoded, the oldest giving
way to a newer one; a credit of the coin, by any path, drops its kept proof.
When a pending candidate of the same coin is taken, the coin is credited from
the kept proof with the candidate's note, through the credit any proof takes,
its publication not sought: as the pending handoff is taken while its sigil's
endpoint cannot be opened, and in every completion pass (`complete_incoming`),
which a pull ends with. The same coin is the coin as its sender appended it
(seed, recipient and amount) at the same index of the sender's pending tree,
not necessarily in the pending tree the candidate's sigil states: a sender
that signed its payment again with more coins holds the same coin at the same
index of a longer tree, and hands it over under the finalisation that took it
in.
A proof settles every candidate of its coin, as one handed over by courier
does; the credit needs of the candidate only its note, and verifies the proof
again. A kept proof is dropped when the credit refuses it for what it is (it
does not verify or is of another window, its coin is credited already, its
recipient does not open, it would overflow the balance), and the candidate is
then completed as any is. It is kept for the next pass when the credit fails
for want of evidence: a proof service out, or one answering with evidence
that does not verify (`Error::InvalidProof` names a service's bad answer as
well as an anchor that is not attested, and a proof kept was checked against
its anchor when it was kept), an anchor not placeable now, or a save that
failed. While a kept proof of a coin is held, no pending candidate of that
coin is dropped, though its own sigil is found unable to land (a sender that signed its payment again at a newer anchor leaves the
original candidate, with the note, and the replacement's proof): the
candidate may hold the only copy of the note that opens the coin, and a pass
whose credit failed for a reason that passes would otherwise leave the proof
with nothing to open it. Such a candidate is counted deferred, and goes with
the first pass after the proof does: refused, aged out of the set, or its
coin credited. A keyfile or backup whose kept proofs exceed the bounds, repeat a
coin, include a credited coin or do not verify is refused. A kept proof is
saved without making the backup due, so a refused entry causes no upload; it
reaches the backup with the next one. A proof to be kept whose save fails
leaves its entry on the courier, neither deleted nor counted refused, and the
pull returns the storage error; the next pull keeps it and deletes the entry.
Which proofs are kept, and so which entries wait on storage, depends only on
the proof and never on whose address the coin pays.

The proof is kept whatever its recipient: one to another issued address of
this wallet is never opened by a note, and ages out of the set. What becomes
of the entry is the same, and so is the work, but for a coin already credited,
which is a copy: dropped before any check, its entry deleted.

**Backup takeover.** A pending coin and its note are in the keyfile and its
backup, but a backup gives way to any later state of the wallet, and what makes
a state later (`Wallet::precedes`) does not compare pending coins or kept
proofs, since a wallet rightly drops a pending coin that never lands, and a
kept proof ages out or is used; requiring a later state to keep them would
lock a copy that dropped one out of backing up for good. A copy of the wallet
that never took a noted handoff, saved more often than the one that did, would
then replace the backup holding the only copy of the note. So before
`back_up` replaces a backup that is an earlier state of this wallet, it takes
over from it each pending coin that carries a note, through the wallet's
pending intake under the mailbox it was taken at (every intake check and the
opening rule apply, and `precedes` keeps that mailbox's opt-in), and each kept
proof while there is room. A coin the wallet has credited, or that no longer
opens, is not taken. One it holds as the same candidate (the same coin under
the same prepared sigil) with no note takes the backup's note, and nothing
else, as for a duplicate handoff from the courier: a coin to an issued
address may have come to the two copies with and without its note. One it
holds with another note keeps its own, so a takeover never changes which
note a coin is credited with. A note-derived candidate always holds the note
its recipient derives from, so it is never held without one. One the incoming bounds have
no room for (`INCOMING_KEPT` coins, `INCOMING_BYTES`, or `INCOMING_PER_COIN`
candidates of one coin), or a note taken onto a candidate held here that
`INCOMING_BYTES` has no room for, stops the upload: nothing is taken and the backup
stays in place (`Error::BackupAwaitsIncoming`, which says it waits for this
wallet's pending coins; the CLI warns of it after each command and the web app
shows it as "Not backed up"), since its note is in no other place a restore
reads. Once this wallet's pending coins land and are credited, or are dropped
as dead, the next upload takes the coin over and replaces the backup. A kept
proof with no room is left out: it only spares a coin the lookup of its
publication, which completes it, or its payer hands it over again. The merged
state is saved, a failed save being the call's error, and its backup
uploaded. A coin taken over is an ordinary
pending candidate from then on, credited by the next pull or completion pass
once its sigil lands. Pending coins without a note are not taken over: their
payer hands them over again, as to any copy that missed them.

Every coin an opted-in mailbox does not take is refused alike
(`WrongRecipient`, its entry deleted): one to another issued address of this
wallet, one to an address the wallet does not know, and one whose note does not
open it. None is kept on the courier and none is answered, so a courier, or
whoever posts there, cannot tell from what becomes of an entry whether its
recipient is one of this wallet's addresses.

A noted handoff (`CourierMessage::NotedHandoff`) at a mailbox that does not
take note-derived coins, for a coin to another address than that mailbox's
own, is neither taken nor refused: the pull leaves its entry on the courier
and passes over it for the rest of the session. Its payer may hold a request
the mailbox opted in for that this wallet no longer knows of: an opt-in is
saved before its request is handed out, but reaches the backup only with the
next upload, so a wallet restored from a backup written before it holds that
address unmarked (a fresh address as one of the restore's lookahead
addresses). Deleting the entry would destroy a payment the wallet would take.
Left, it is taken by a later session once the address is opted in again
(`WalletService::accept_noted_at`; the payout service opts its standing
address in at every start), or it expires at the courier (seven days by
default). Every such handoff is left alike, whether or not its note opens its
coin under this account's identity, so what becomes of the entry does not
tell that the mailbox is this account's; a coin already credited is a copy,
deleted as any copy is. The cost is that whoever can post to such a mailbox
can leave noted entries there until they expire, filling it sooner than
entries the wallet deletes. A plain handoff of such a coin there is refused
and deleted (`WrongRecipient`): the payer sends a noted coin's note with every
handoff of it.

**Bookkeeping.** Request status (`request_status`) goes by the address each
coin pays, so a note-derived coin does not count toward the opted-in request,
which is a standing one any number of noted payments reuse. The payee's history
names the derived address as the coin's counterparty. On the payer's side the
payment is recorded against the request's mailbox opening as any other, and
counts as a payment of the request (`has_paid`, `settled_introduced`) by that
opening and the note it was sent with, though its counterparty is the derived
address. The opt-ins are kept in the keyfile and the backup (`precedes`
requires a later copy to keep them). A wallet restored from its words alone
takes no note-derived coins until an address is opted in again; the noted
handoffs that came meanwhile wait on the courier, as above.

**Privacy.** A request that carries the identity publishes the payee's
account identity to whoever holds it. Revealing a coin's blind lets a third
party verify that the coin's recipient opens under that identity. Verifying what the note
says needs the exact note bytes. Separately, the identity also enters the
seeds of coins the payee later *sends* (`coin_seed` over
`AccountRecord::hash`, which covers the identity, the post-payment balance and
the current public key): someone who receives a coin from an account whose
identity is published can verify a guess of that account's balance right
after that payment if the relevant public key and balance are known or
guessable, and may thereby link the account to a ledger key. Publishing the
identity alone reveals neither. Through this mechanism it reveals nothing of
payers' identities or balances. An account should opt an address in only if
that is acceptable.

## Courier client

`courier::CourierClient` is one courier as the wallet uses it: built from the
courier's URL, which is parsed into the origin and path prefix its signatures
cover (`glass_core::courier::PublicUrl`, the node's own implementation), and
the network's request prefix, which envelopes are bound to. Listing, reading and
deleting a mailbox entry, and reading a backup, carry `Authorization: Mailbox …`,
a signature by the address's mailbox key (the backup key, for a backup) over the
method, the target with its prefix, and the time `t`
([API](../API.md#courier)). A post carries the address's mailbox opening and no signature.
The time is the wallet's clock plus the courier's lead over it, which is kept
across requests and learnt from the `Date` header of a `401`, after which the
request is sent once more; a wallet with no clock starts at zero and learns the
courier's time that way. One lead serves every courier of a service, since it
is the local clock's error. The courier's list responses are sealed to the
address, so a replayed signature shows a replayer no mailbox.

## Backup and restore

The account is backed up, encrypted, at a courier after every change, so the
12 words alone restore it (`crates/wallet/src/{wallet,service}.rs`,
`crates/core/src/backup.rs`).

**What it holds.** The backup is the keyfile's account record — the bound ID
accumulator, the account state and its validity proof, the plaintext coins
behind the accumulator roots, the pending sigil as prepared with its receipt,
the last finalisation, the pending incoming coins, the proofs kept for a
note ([notes](#notes-with-coins)), the rotation index, state
blind, issued-address counter, history and
revision — and never the seed, the BIP39 entropy or any private key: the keys,
salt and address blinds re-derive from the seed and the record
(`Wallet::seal_backup`; a test checks the plaintext holds none of them). Its
plaintext is versioned by the keyfile format; a backup in an older format
does not restore (`WalletError::OlderBackup`), and the next upload replaces
it.

**App data.** The keyfile and backup also carry an opaque blob of at most
64 KiB (`MAX_APP_DATA_BYTES`; `WalletService::set_app_data` refuses more with
`WalletError::AppDataTooLarge`, and a keyfile or backup holding more is
refused). The wallet never reads it: the web app fills it with the data it keeps
only in the browser (payee labels, its own requests, gifts), so a restore
brings it back ([the web app](../web/README.md)). Setting it saves the wallet
and makes a backup due, like any change. It is encrypted like the rest of the
backup, and it holds gift secrets, so the backup key protects them: whoever
holds the 12 words can read them.

**Size.** A courier keeps backups up to 1 MiB (`MAX_BACKUP_BYTES`).
A standalone outgoing payment uses all sixteen stored coin slots of a Send,
but its fifteen fillers are stored as their 32-byte seeds, so it adds about
840 bytes with its finalisation and history row (sixteen whole coins would
take about 1.5 KiB on their own). About twelve hundred such payments can fill
the backup. Batching payments in one Send shares
the slots and reduces the space per payment. The history is not needed to resume, only the
coins and ratchets are, but it stays in the backup, since a restored wallet
is expected to show it. A backup over the limit is refused (`413`,
`Error::BackupTooLarge`), which the CLI warns of after each command and the
web app shows as "Not backed up"; the keyfile still holds the whole wallet.
The service then reports that error without sealing or uploading the backup
again until the wallet next changes. The bounded parts are a small share of
the limit: pending coins take at most 256 KiB (`INCOMING_BYTES`), kept proofs
128 KiB (`KEPT_PROOF_BYTES`) and app data 64 KiB.

**Keys.** From the seed alone, not the accumulator, so the words find the
backup that holds the accumulator: a backup signing key
`H(0x08 ‖ seed)` (`IDSeed::backup_key`), whose x-only public key names the
backup, and a cipher key `H(0x09 ‖ seed)` (`IDSeed::backup_cipher_key`). One
seed has one backup.

**Encryption.** XChaCha20-Poly1305 under the cipher key, a fresh random
24-byte nonce per backup, and the backup's public key as associated data; the
stored bytes are the nonce and the ciphertext.

**Upload.** Each save counts a revision. Account, ledger-state and link
changes mark the backup due, as does the start of each session. An automatic
cross-tab reload uses `WalletService::reopen`: if all wallet state except local
lookup bookkeeping and revision matches the existing instance, it retains that
session's backup state, including an upload still owed after a failure. A real
wallet change starts with a backup due. A fresh `open` retains the normal
once-per-session upload. A save that only records unsuccessful publication
lookups updates local retry progress without making another backup upload due.
Its revision preserves ordering when a later account or link change is backed up.
What is uploaded is the committed keyfile (`Committed`, described with failed
saves above), the one the next session opening storage reads, never
the wallet in memory. So `back_up` first makes sure storage is known to hold
the wallet as it is, as every step that waits for a durable save does
(`ensure_saved`): a change not saved yet, one whose save failed and that memory
kept (storage could not be read back), and the payment of an interrupted `pay`
that `open` unmade in memory are saved, as a later revision, and a keyfile
storage reads back that no save that succeeded wrote (one `open` read, or one
renamed into place by a save whose directory could not then be synced) is saved
again as the same bytes, with no new revision, before anything is uploaded;
when that save fails, it is the call's error and nothing is uploaded, and a
retry saves again rather than upload what was only read back. Uploaded without
that save, the backup would be the keyfile from before the change: a restore
would bring back a payment the wallet undid, and once the change was saved, the
next session would refuse the backup as a conflict, since it would not be an
earlier state of what it opens. Uploaded on a read-back alone, it could hold a
keyfile a crash then loses, and the next change saved would meet it as a
conflict the same way. Nor is a keyfile storage no longer holds uploaded: a payment
`pay` unmade with a save that reported an error, storage reading back the
wallet without it, is not uploaded from the keyfile that held it, and a
keyfile that storage holds after a save that failed makes the backup due like
one saved. So the backup is never ahead of the keyfile, nor beside it.
`WalletService::back_up` uploads it to the network's backup courier
(`Network::backup`; the CLI's courier, the web app's `network.json` courier
whichever courier the user names) with `PUT /backup/{key}` ([API](../API.md#courier)):
the digest of the backup it replaces (all zero for the first), a BIP340
signature by the backup key over `H_bak(origin ‖ previous ‖ digest(backup))`
with the origin the client's `PublicUrl` gives, and the backup. The courier
replaces only the backup the upload names, so an older signed upload cannot be
replayed over a newer one, nor at another courier. Reading it (`GET
/backup/{key}`) is signed by the backup key too, which restore derives from the
words. Like `deliver_pending`, `back_up` is best effort: the CLI calls it after each
command, the web app after each background cycle (but not for the wallet its
login screen makes ahead, until Create takes it), and a failed upload is tried
again on the next call. It runs inside a payment at one point only:
`publish` uploads the backup once it has signed and saved a new sigil and
before it submits it, so the backup holds the sigil before the publisher
does and a device lost after the submission is restored with it. That
upload is best effort too: a courier that fails does not stop the payment,
and one that is slow holds it for at most the transport's timeout. The courier keeps a backup for a year after its last
upload, so the upload each session starts with keeps the backup of a wallet
that has not changed. A session first reads the backup the courier holds
(a new wallet skips this). When the courier holds another backup than the one
named (`409`), the wallet reads it and replaces it, once, only if it decrypts
to this wallet or an earlier state of it, or opens under this seed and holds
an older format (`WalletError::OlderBackup`). Before it replaces an earlier
state, it takes over that state's noted pending coins and kept proofs ([backup
takeover](#notes-with-coins)) and the further-along states of the Lightning
payments both hold ([Lightning payments](#lightning-payments)), saves, and
uploads the backup of the merged state. An earlier state, as checked by
`Wallet::precedes`, belongs to the same account, has fewer saves, and records
ratchets, coins, addresses, transfers and recovered routing windows that the
wallet still holds. The replacement also preserves saved contact-card
assignments and rotation progress, each for the same peer: a contact is told
apart by the address of the first card the wallet held for it, so a diverged
copy that gave the same contact id and card index to someone else is refused. It can record an acknowledgement or a
later rotation. It must also hold every request record the earlier state holds,
moved on at most (**Request records**): an open request still recorded, open or
settled, a settled one settled as far (a record or the tombstone it left), and
every tombstone; and every decline owed, for the contact it is owed: that
contact's record of the request, settled (still owing the decline, or having sent
it), or the hash among that contact's declines or cancellations once the record
was dropped. So a copy with more saves that never collected a request cannot
replace the backup holding the only durable copy of a request its contact sees
open, one that missed a payment or dismissal cannot bring a settled request
back open, and one that dismissed the same request having had it only from
another contact, and so never owed this one a decline, cannot replace the backup
that owes it. A mailbox the earlier state holds contested (**Names**) stays so:
every record the later copy keeps to it is contested, so a copy that never
had one of the requests to it (one that heard Alice cancel before her request
came, say, and had it only as Carol's forward) cannot replace the backup and
then tell Carol a payment to Alice's mailbox. A settled record's arrivals are not
compared: a later copy that settled the same request without having found one of
its entries (one taken at a collection courier only the earlier copy used)
replaces a backup that still records that entry's failed deletion, and a wallet
restored from it no longer tries the deletion, so the entry stays at that courier
until it expires there. This needs a deletion that failed and a second copy
diverging from the first; requiring the later copy to keep a settled record's
undeleted arrivals would instead refuse every copy that has deleted them since.
Tombstones are bounded, so a copy that dropped one the earlier state
still holds is refused as a conflict, though nothing open is lost; so, likewise,
is one that dropped every record to a contested mailbox and then took a new
request to it from one contact. A pending sigil in the earlier state must have ratcheted here
or still be pending under the same key. Only the ledger distinguishes a
re-sign from a diverging copy's sigil. If one of these checks fails, the wallet
returns `Error::BackupConflict` and the stored backup stays in place.
A wallet restored from its backup counts two more addresses issued than the
backup does, so `restore` saves it as the next revision: it is then a later
state of that backup, and the sessions after the restore, which read the
held backup back, replace it.
`precedes` orders
compatible copies by their saves alone and does not compare the ledger state
ℓ, so of two copies that diverged only in ways it allows (one moved ℓ up,
the other saved more often, issuing addresses, say), the one with more saves
replaces the other's backup though its ℓ is older: the backup's ℓ goes back.
Nothing is lost: each copy keeps its own keyfile, a stale ℓ is sound, and
the next ledger state update moves it up again. The CLI warns of a failed
upload after each command, and the web app shows "Not backed up" with the
reason until an upload succeeds.

**Restore.** `WalletService::restore` takes the words, fetches the backup
their key names, decrypts it, and rebuilds the wallet through
`Wallet::build`, as a keyfile is checked: identity, keys and addresses
re-derive from the seed and the backup's accumulator. The CLI's
`wallet restore` reads the words from stdin; the web login's "I already have a
wallet" restores this way and says when there is no backup. It replaces
only the unused wallet its login screen made ahead, or a keyfile this version
cannot read: `GlassWallet.restore` and `import_keyfile` refuse to save over
any other stored wallet unless the caller says it is that one, and the app
says so only while no tab has taken that wallet as the user's. A stored
wallet made on another network is also preserved: `GlassWallet.stored_on_other_network` tells it apart
without opening it, `GlassWallet.previous_network_keyfile` hands its file out for
saving, and only the user's explicit choice in the web app clears it
(`clear_keyfile`) before a new wallet is made or restored
([web app](../web/README.md)).

**Trust.** The courier sees the backup's public key and ciphertext, its size,
and when it changes, so it can tell how often an account changes, but not the
account, its addresses or its balance. It can withhold or lose a backup, or
serve an older one it kept. That restores an older state of the account: coins
received since are missing until their proofs are received again, and once the
newer state has published a sigil, the older one cannot spend, since its
next key is already spent and its exclusion check fails: `publish` then
looks the key up, and where the ledger holds a sigil under it fails with
`Error::StaleWallet`, which says the wallet is behind its account, instead
of a failed range proof. No courier fault is needed for this: a device lost
after its sigil reached the publisher leaves the same older backup, where
the upload `publish` makes before submitting did not reach the courier. While that sigil has not landed, the restored
wallet cannot tell: it signs another sigil under the same key, which the
publisher refuses as a conflict while it holds the first. Backups are not
priced, so anyone can fill the courier's backup cap, after which new backups
are refused (`507`) until some expire; the cap is apart from the mailboxes',
so this never stops deliveries. A wallet no session opens for a year loses its
backup; its keyfile, or a saved copy of it, still holds the whole wallet. The
web app also asks the browser to keep its storage (`navigator.storage.persist()`).

## Withdrawals

A withdrawal ([spec](spec.md#withdrawal-flow)) is an ordinary payment whose
recipient is not an account. `WalletService::withdraw` pays an on-chain
**withdrawal commitment**, `H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)` over the
L1 `scriptPubKey` and a fresh random salt
(`glass_core::claim::withdrawal::WithdrawalOpening`), in a hash domain apart
from addresses, so no account can ever receive it and the bridge can never pay
an account's coin. `Send` constrains nothing about the recipient field, so the
account relations are untouched; the wallet keeps the opening beside the
payment (`Wallet::withdrawals`, in the keyfile and the backup: the script is
the user's choice, so nothing re-derives it from the seed).

Before the coin is made the wallet fetches the bridge's policy
(`GET /status`), checks that the bridge's key is the pinned `bridge_key`, and
checks the script's type and the amount against the policy and the script's
dust limit: a coin to a script the bridge will not pay is spent and unpayable,
like a deposit with a malformed `OP_RETURN`. The policy's minimum already
covers the payout's fee: a bridge refuses to start with a `min_value` below the
1 sat/vB fee plus the dust limit of any script type it pays, and refuses a
claim for a smaller coin whatever its policy says, since it would otherwise
record as paid a coin no transaction could pay. The status also carries
`fees`, each paid script type's size fee for a payout with one input and no
change (`BridgeStatus::fees`, wasm `bridge_status().fees`, with
`l1_address_type` naming an address's type), so the app can show about what
the payout will take before the coin is spent; a payout needing more inputs
pays more, and the real fee is known from the claim record. A bridge that
does not send `fees` gives none, and a type name the wallet does not know
makes the status malformed, as in `scripts`.

A payout is public on L1, so the wallet does not reuse a withdrawal script
([spec](spec.md#withdrawals)): `WalletService::withdraw` and `withdraw_with`
refuse a script that any earlier withdrawal in the wallet's record paid to
(`Error::WithdrawalScriptReused`, naming that withdrawal;
`Wallet::withdrawn_to`), first of all, before the bridge is asked anything or
a coin is made. Every recorded withdrawal counts, whatever became of it: the
bridge was, or may yet be, handed its opening. The record is the keyfile's and
the backup's, so a reloaded or restored wallet refuses too; a wallet created
anew from the words alone, without the backup, has no record and cannot. The
salt is fresh for every withdrawal regardless, so the commitments never match.
A user with a single L1 address can ask for the reuse explicitly
(`WalletService::withdraw_reusing_script`): the payouts to that script are
then linked on L1 by it. Both frontends refuse first, say why, and take the
reuse only as the user's own choice. The CLI's refusal names `wallet withdraw
--reuse-script`. The browser binding says beforehand whether an address was
withdrawn to (`GlassWallet.withdrawal_address_used`), so the app warns before
an amount is entered and offers a new address or Use anyway
([web app](../web/README.md#withdraw)); its `withdraw` refuses a used address
with `scriptReused` on the error unless called with `reuse_script: true`.

Then one coin, one `publish`, and
as soon as the receipt is held the **claim** — the coin's `CoinHandoff`, the
pending coin exactly as a payee would get it, plus the opening — goes to the
bridge (`POST /claims`; `WalletService::claim_withdrawal`), so the wallet may
go offline: the bridge completes the proof itself once the sigil lands, as a
payee does. The bridge's acknowledgement, its signature over the coin's
**withdrawal key** `H(0x0f ‖ identifier ‖ recipient ‖ amount_le)`, is checked
under `bridge_key` and kept; the payment is marked `Delivered`, as a payee's
coin is on delivery. A wallet that held no receipt, or could not reach the
bridge, claims later with the proof once ratcheted (`wallet withdrawals` does
so for every unclaimed withdrawal). The wallet's own `ratchet` is independent
of the claim, as for any payment.

`WalletService::refresh_withdrawals` asks the bridge where each claimed
withdrawal stands (`GET /claims/{key}`). Before recording an outcome it checks
that the returned key is the requested withdrawal's and verifies the returned
acknowledgement under the pinned `bridge_key`. A wrong key or invalid
acknowledgement is a hard error and leaves that withdrawal retryable, including
after reload. A payout reply from polling or claim submission must also match
the withdrawal's key, script and amount. A mismatch returns
`WrongPayout` before recording the acknowledgement or outcome. Hex fields are
compared as decoded bytes. Polling continues past failed requests and invalid replies, saves
valid outcomes for the other withdrawals, then returns the first error. A save
failure takes precedence over reply errors. The acknowledgement authenticates
the claim key; the reported outcome still relies on the configured endpoint's
transport integrity.
For an on-chain withdrawal, the CLI and browser show **Payout recorded** once
the bridge reports `payout_recorded`. This can happen before the Bitcoin
transaction is signed. The wallet saves the record time and stops retrying the
claim. The bridge's claim lookup exposes the signed transaction ID once available.

The spec has the wallet report a withdrawal as paid once an L1 transaction
carrying the withdrawal key pays the script
([spec](spec.md#withdrawals)). This wallet never reports an on-chain
withdrawal as paid: `payout_recorded` (`Withdrawal::state_name`; "payout
recorded" in the CLI, "Payout recorded" in the browser) says what the bridge
said, in an unsigned reply the wallet matched to its own key, script and
amount, and nothing about L1. The wallet has no view of L1: it talks to the
publisher, the proof services, the validator, couriers and the bridge, holds
no L1 endpoint (`Network::explorer` only builds links), and by default this
demo's bridge broadcasts nothing, so there is no transaction to see. Reporting
`paid` as the spec means it would need all of:

- the payout's `txid`, which `GET /claims/{key}` already gives once the
  transaction is signed and which the wallet's client does not read;
- an L1 data source reachable from the CLI and from a browser (an
  Esplora-style REST endpoint, with CORS), named in `Network`, to fetch the
  transaction and its block;
- the transaction decoded and checked: output 0 pays the withdrawal's script
  the coin's value less the 1 sat/vB fee, and an `OP_RETURN` output carries
  the withdrawal key ([API](../API.md#payout-transactions));
- that transaction authenticated as in the L1 chain, at some depth. Without
  it the L1 endpoint is a second unsigned source saying what the bridge says.
  It takes a Merkle proof to a block header and the header tied to the chain
  the wallet follows: a header chain checked for work (or for the signet
  challenge on Mutinynet), or an L1 block hash the validator-attested ledger
  commits to, which no ledger leaf does today.

The first three are a bounded addition; the last is new light-client
machinery or a protocol change, and is why the wallet stops at the bridge's
word. Users can check the payout in their own Bitcoin wallet.
An **expired** outcome requires evidence covering the full admissible interval
under the bridge's own canonical ledger. The bridge verifies a window proof
or checks the retained sigil records against the history commitments for those
blocks. A **rejected** outcome means a verified competing publication used the
key in that interval or the associated coin failed its check. A pruned
or unreadable publication leaves the claim acknowledged until the bridge can
verify the original publication or receives a completed coin. See
[bridge settlement](../API.md#payout-transactions).

An unpaid pending claim, including an acknowledged or rejected one, may be
replaced by a verified pending handoff whose sigil has a later anchor, or a
completed coin of the same leaf. The bridge opens the sigil's anchor in its own
ledger (`ledger_ref_of`) and refuses a pending claim if the ledger has never
had that root; the prepare proof names the anchor's block count, so no ordinal
is stated or compared. A later handoff takes a sigil signed over a later root
and its receipt. A held completed
coin may be replaced by a different verified completed coin only when the
held anchor lacks complete publication evidence and the replacement anchor has
it. Merely changing proof bytes does not append another synced claim record.
While a held completed coin lacks that evidence the bridge reports it
`acknowledged` with a `reason` saying so (`GET /claims/{key}`, and the reply
to a retry of the claim), rather than leaving it to look like a claim waiting
for confirmations; it is paid with no further request if the bridge's index
comes to hold the anchor's block. The wallet does not show that reason yet:
`wallet withdrawals` reports such a claim as acknowledged.
The withdrawal key stays the same; replay replaces that key's unpaid record,
so reopening preserves one claim. A recorded on-chain payout makes that claim
final. A verified retry returns the stored
acknowledgement and outcome with `new: false`, without writing another record
or paying again. This lets `wallet withdrawals` recover a lost acknowledgement,
including after wallet reload, using either the pending handoff or its completed
coin; the wallet verifies and persists that acknowledgement and outcome.
The script policy is an admission check on a coin the bridge holds no claim
for. Once the bridge holds a claim for a coin, that key was admitted under the
policy in force when the coin was spent: after a restart with a raised minimum
or a removed script type, an identical retry still returns the stored
acknowledgement, an expired or rejected attempt can still be replaced, and a
recorded payout can still be recovered. Such retries keep the handoff,
opening, receipt and ledger-anchor checks; a coin with no held claim meets the
current policy.
Unpaid-claim replacement reuses the existing claimed-log encoding. The
recovery changes introduce no additional hash preimage, consensus rule, or
keyfile encoding change.
The CLI's `wallet withdrawals` refreshes outcomes before selecting retries,
including acknowledged, expired and rejected claims.
`WalletService::claim_withdrawal` re-publishes an expired or rejected pending
finalisation through the usual authenticated death check;
only a verified bridge acknowledgement clears an old unpaid outcome. Failed
publication or claim requests keep the replacement signed state and the
expired outcome retryable across reload. A successful replacement resumes
outcome polling and does not debit the coin again.
Until then a claimed withdrawal awaits the sigil's depth.
Claims with completed coins wait for complete publication evidence; if that
evidence is absent or rewound, the claim stays unpaid and may be replaced by
a verified coin whose time has complete publication evidence. No timeout
can establish that the coin never landed.
Settlement caches a verified coin's time while that exact claim remains
acknowledged. A replacement supplies its own time for the depth check.
The claim log syncs every record before applying it, recovers an unterminated
last line on startup, and refuses malformed complete lines. A log write failure
blocks further appends until restart and makes `/health` return HTTP 503.
Depth counts only from a verified L1 location carrying the complete canonical
block at the coin's time. A pending handoff must also name a sigil in
that block; partial carriers and orphaned locations do not count. Of several
complete locations the earliest still on the chain is the one counted from:
anyone can post a copy of a signed bundle or batch in a later DA block, and a
copy that moved the location forward would hold a withdrawal below depth for
as long as it was repeated. After a reorganisation orphans the earliest
location, the next one takes its place.
The default depth is 1: this provides no reorg margin, and a paid record is
final. Configure a larger depth for a confirmation margin. Bridge policy from
`/status` is unsigned and depends on the configured endpoint's transport integrity;
the pinned key authenticates acknowledgements, not policy. Ordinary bridge claim
failures return a `Withdrawn` result with its id, key and `claim_error`, and
ratcheting still runs. The CLI displays the failure and tells the user to retry
the existing claim with `wallet withdrawals`, never repeat `withdraw`. A retry
with the coin's prepare proof of its finalisation after ratcheting clears the failure if it succeeds.
Bad acknowledgements and wrong claim keys remain hard errors, as do local
wallet and persistence failures. Once the withdrawal is persisted, publication
errors also carry its id and key and explicitly warn against repeating
`withdraw`: run `wallet publish`, `wallet ratchet`, then `wallet withdrawals`
to recover the existing payment. A publication error does not establish whether
the publisher accepted the sigil. The opening and signed state remain persisted;
a publication retry resends that signed state rather than creating another coin.
The CLI is `wallet withdraw --to <address|hex script> --amount <sats>
[--reuse-script]` and `wallet withdrawals` (a Lightning destination given to
`withdraw` is paid through the Lightning payout service instead: [Lightning
payments](#lightning-payments)); an address is checked against the DA chain's network
(signet for Mutinynet, regtest for `da = "regtest"`). Both Bitcoin test chains
use the `tscsv` payment-request prefix; only memory DA uses local `rscsv`.
Raw hex scripts have no address-network check. A memory ledger accepts
addresses from any network.

Earlier withdrawal compatibility: consensus version 11 introduced the three
on-chain withdrawal hash domains and claim/acknowledgement encodings over version 10. Sigil ingestion
rules are unchanged, but repository versioning policy versions these protocol
formats together: all wallets and services must match, and existing node data
directories must be rebuilt. Keyfile format 20 adds withdrawal state to format
19, format 21 the withdrawal token of an unacknowledged claim, and format 22
drops the DA height and confirmations from a paid outcome. Format 23 adds
typed Lightning withdrawal openings and pending payout state. Format 24 adds
the identity of the network the account was made on, under consensus version 14, which changed every commitment, coin
identifier and root a keyfile holds. Format 29 introduced the compact
publication proofs of consensus version 16, and format 30 stored the complete
account proof statement. Format 31 added the consensus window to proof
statements. Format 32 holds state under consensus version 18's hashes. Format
33 holds version-19 network state and deployment-bound requests, and format
34 holds coins that pay consensus version 20's addresses. The wallet requires
format 44, which adds the approved routing fee cap of each Lightning payment to
format 43. Format 43 holds consensus version 23's account records, sent coins and
finalisations, and keeps what format 42 added: the notes sent and received
with coins (`Recipient::note`), a pending coin's with each of its candidates,
so the coin credited keeps the note its accepted handoff came with, the
addresses whose mailboxes take note-derived coins, with a pending coin so paid
the index of the mailbox that took it, the completed coins such a mailbox
refused for want of the note that opens them, kept until a pending handoff of
the same coin brings it ([notes](#notes-with-coins)), and the Lightning
payments made through the Lightning payout service
([Lightning payments](#lightning-payments)). Format 42 no longer holds
Lightning withdrawal openings or pending payout state: consensus version 22
removed the Lightning withdrawal opening, so a withdrawal is on-chain only. It is on
format 41, which adds the keyfile's instance (below), on format 40, which records the courier each card given with a payment names,
keeps one record of each request a contact sent (see Contacts) and records
the contact each payment went to, on format 39's share-card setting and format
38; format 36 adds the record of a payment a `pay` is making and the intent each
sent payment was made under. Format 35 is for consensus version 21. Older
formats are refused and a wallet is created anew.

**Post gate.** A bridge may admit a coin it holds no claim for only with a
withdrawal token ([API](../API.md#post-gate)), which its `/status` says
(`gate`). `WalletService::withdraw_with` takes the token and refuses a gated
bridge without one (`TokenRequired`) before any coin is made. It also asks
the bridge whether it would take the token (`POST /tokens/check`) and stops
with `TokenRefused` and the bridge's reason if not, again before any coin
is made: a coin made with a spent token could not be claimed. The bridge's
yes reserves nothing, so a token another coin takes between the asking and
the claim is still refused at the claim, with the coin made; that case is
the retryable one below. A failed save does not say what is in storage,
since a keyfile can be replaced and the failure come after, from making it
durable; so storage is read back before the coin is called unmade
(`persist_or_restore`). If it holds another keyfile, the coin was never
saved: the wallet goes back to what it was, the token with it, and the
failure is an ordinary one, so nothing counts the token as used for a coin a
reload would not have. If it holds the withdrawal, or nothing is known of
what it holds (it cannot be read, or holds no wallet), a reload may find the
coin: the wallet keeps it and the failure names the payment
(`WithdrawalAfterSpend`), as every failure after the save does.
`WalletService::withdrawal_post_code` gives the word this wallet's post on X
must carry, and `WalletService::withdrawal_tokens` claims the post for its
tokens (`glass_wallet::withdrawal_tokens`). The post secret and every token's
nonce and blind derive from the seed, the issuer, the epoch and the gate's
key, so a restored wallet writes the same code and gets the same tokens from
the post it already made; the caller keeps count of the tokens it has used.
Each response's proof is checked against the gate's published key, which
like the policy is unsigned and rests on the endpoint's transport. The token
is kept with the withdrawal in the keyfile until the bridge acknowledges the
claim, so a retried claim carries the same one and spends no other. The hash
of every token a withdrawal was given stays with it for good
(`Wallet::used_withdrawal_token`), in the keyfile and the backup, so the
wallet, a restored one included, can say which of its tokens are used. If the
bridge refuses it as spent or not its own, the coin is already made and the
claim stays retryable: `claim_withdrawal_with` makes it with another token.
The CLI has `wallet withdrawal-code`, `wallet withdrawal-tokens <post>` and
`wallet withdraw --token <hex>`; `wallet withdrawals --token <hex> [--payment
<id>]` gives a replacement token to a withdrawal the bridge has not
acknowledged (the one named, or the oldest), since repeating `withdraw` would
make another coin.

What a successful withdrawal demonstrates has the same limits as a payment:
the coin's account validity rests on the PCD stub
([status](status.md)), and this demo's bridge by default records the payout
it would make rather than paying BTC, since nothing backs the ledger's value.
A bridge run with a funded payout key does broadcast it, from that key's own
balance ([API](../API.md#payout-transactions)); the wallet's `withdrawals`
still reports the recorded payout, and the transaction's id is read from the
bridge (`GET /claims/{key}`). The
wallet trusts the bridge for liveness as deposits would trust it for custody;
the acknowledgement and the coin are its evidence of an unpaid claim.

## Lightning payments

A wallet pays Lightning through the network's payout service (`glass lightning`,
[API](../API.md#lightning-payout-service)), named by `Network::lightning`
(`--lightning` or `[wallet] lightning`, else `[lightning] addr`, in the CLI;
`lightning` in the browser's `network.json`). Starting a new Lightning payment
requires this setting. The service
runs a Glass wallet of its own and an LND node; what it pays is an ordinary
Glass payment to it, so there is no Lightning-specific opening, claim or
bridge state.

`WalletService::pay_lightning` takes a Lightning address (`name@domain`) or
a BOLT11 invoice, amountless or naming exactly the amount, the amount the
payee receives in whole sats, the routing fee cap the coin funds besides
(`pay_lightning_with_cap`; `pay_lightning` funds none), for an address optionally its payment details (LNURL-pay
metadata) as the user saw and approved them (`WalletService::lightning_address`),
and optionally an intent, the caller's name for the payment:

1. It settles an earlier payment or withdrawal that never returned, as `pay`
   does, before anything else: one that signed refuses this payment, once
   (`PaymentInterrupted`), so a retry after a lost answer is not paid again.
   Asked again under an intent it already holds a payment of, it returns that
   payment even if no payout service is configured. Reusing an intent with
   different terms (destination, amount, fee cap, an address's details) pays nothing and
   fails as `IntentConflict`. It lands the wallet's last payment first, as
   `pay` does, up to the given wait: a sigil the publisher never confirmed
   taking is sent again, one that can no longer land is replaced, the ratchet
   is waited on, and the completed proofs of the payments it lands are handed
   over. It reads the service's terms (`GET /status`), and pays nothing
   through a service that says it is paused (`paused`: its files are behind
   what LND or the ledger shows, which its operator settles): the Lightning network,
   the bounds of one payout, its courier, which must be the wallet's own,
   since that is where the refund is delivered, and its standing request,
   naming no amount and that courier, and carrying the service's account
   identity. A pasted invoice is checked here
   (signature, that network, unexpired, the amount, and at most
   `lightning::MAX_INVOICE_CHARS` characters, so its instructions fit in a
   note); an address without
   approved details is asked for its terms through the service, and the
   amount checked against them; so is the balance.
2. It makes a refund request on a fresh address (no amount, the wallet's
   courier) and keeps the withdrawal in the keyfile (`LightningPayment`,
   state `Recorded`): a random withdrawal id, the destination with the
   SHA-256 of the address's metadata (not the metadata, which may run to
   tens of kilobytes and would otherwise be carried in the keyfile and its
   backup for every payment; the instructions, a retry's terms and the
   evidence of payment need only the digest), the amount, the refund request, a random 32-byte
   salt, the intent, and the payout service's URL as the wallet is
   configured with it (`LightningPayment::service`), where the payment is
   followed. The record is saved before the payment is made, so
   a retry under the same intent, after a restart even, pays under the same
   withdrawal, which the service pays once; a retry of one recorded but
   never paid keeps its withdrawal id, refund request and salt too, so it
   sends the same instructions and its coin pays the same address. Instructions too long for a note are refused here,
   before anything is recorded: the refund address is saved with the record,
   in one save, so a payment refused leaves no unused address to pull.
3. It pays the standing request the amount plus the approved routing fee
   cap (below) as it pays anyone
   (`WalletService::pay`), with the given wait, under the intent
   `lightning:<withdrawal>`, with the withdrawal's instructions
   (`lightning::Instructions`: the withdrawal, the destination, the amount
   the payee receives, the fee cap,
   the Lightning network the terms named, the refund request, for an
   address its metadata's SHA-256, so the note stays small whatever the
   metadata holds, and the salt) as the coin's note
   (`Recipient::note`). The standing request carries the service's
   identity, so the coin pays the address those exact instructions derive
   under it ([note-derived recipients](#notes-with-coins)), not the
   request's own; the service takes only such a coin as a payout, and
   returns any other to the refund request its note names, or keeps it if
   it cannot. Once the payment is in the history the record names
   it and is `Sending`, in the same save that ends `pay`'s record of the
   payment under way, so storage never holds the payment made with its record
   still recorded. The running wallet takes the record only once that save
   succeeded, and the call then returns with nothing more awaited: a caller
   that stops waiting earlier leaves the payment's record under way, and the
   next payment is refused once. A confirmed refusal before spending drops the
   unpaid record and returns the payment error. A payment made whose record could
   not then be saved fails as `PaymentAfterSpend`, naming it, so that the
   caller does not pay twice. A record left `Recorded` is settled from the
   history by that intent on the next Lightning call: `Sending` if its payment
   is there. An unpaid record with a caller intent keeps its withdrawal ID, refund
   request and approved terms across status refreshes and restarts; it is
   resumed while the service pays on the same network through the same
   standing request, judged by its terms, the identity it carries included
   (the recorded note derives the coin's address under it), not by the
   nonce the service signs it with anew on every start; otherwise the
   retry pays nothing. The retry and later status checks use the saved
   service URL. A standing request is public and identifies the coin's
   recipient, so serving the same request at a new URL does not move the
   payment there. An unnamed unpaid record can be discarded.

From there the wallet may close. The service pays Lightning as soon as it
holds the coin preconfirmed, which is seconds after the payment, so a
pasted invoice practically never expires and an address never does: it is
asked for a fresh invoice on every attempt. If Lightning keeps failing, the
service returns the coin to the refund request after its retry window
(`retry_secs`, ten minutes by default, or a pasted invoice's expiry if
sooner); the refund is an ordinary incoming payment the wallet takes on its
next courier pull. The service can do neither before the coin reaches its
courier: the CLI says so when the handoff failed, and `wallet withdrawals`
hands pending and completed proofs over again before it asks the service.
A pending coin is handed over only with the publisher's receipt for its
sigil, so a payment whose wallet stopped after signing, before the
publisher answered (a process killed, an answer lost), cannot be handed
over as it stands: `wallet withdrawals` first sends a pending sigil that
has no receipt again, as `wallet publish` does (`WalletService::publish`
resends a signed sigil unchanged), and then hands the coin over. Such a
payment also stands as cut short after it signed, so the next payment is
refused once (`PaymentInterrupted`), as after any `pay`; its record reads
`recorded` until the service's status names it made.

`WalletService::refresh_lightning` asks where each payment not yet paid or
paid back stands (`GET /payouts/{id}`), at the service it was made through
(`LightningPayment::service`), and keeps it:
`Sending`, `Paid`, `Refunding`, `Refunded`, `Lost` or `Kept`, with the
service's reason (why the last attempt failed, the coins are coming back, or
the coin is kept). `Lost` is the service's `lost`: its wallet dropped the coin
as never to land, so nothing was paid over Lightning and the service holds
nothing to return. `Kept` is its `kept`: it holds the coin and cannot return
it (the coin carries no usable refund request), and its operator may settle
it. Neither is final, and both are asked about again: should a lost coin land
after all (the paying wallet re-signs a sigil that can no longer land, the
payment still in it), the service pays it or returns it, and a kept one may
be settled. A payment moves forward only (`LightningState::yields_to`):
`Sending`, `Lost` and `Kept` are one stage and replace one another as the
service says, then `Refunding`, then `Paid` or `Refunded`, so an answer
older than one already kept (two scans crossing) never moves a payment back
and nothing moves a final one. A lookup started while the wallet shows `Refunding` can
replace that state with `Lost` if the service reports that the coin never landed.
An earlier lookup can describe the coin before it was found again, so its
`Lost` answer leaves the pending refund and its reason in place. `Kept` does not replace `Refunding`: a coin is kept only for want
of a usable refund request, which one being refunded has, and either way
the service holds it. A retry under the intent of a lost or kept payment,
as of any made, returns that payment and pays nothing: its coin is spent in
the paying wallet's history, and is paid on or returned should it land or
be settled, so a second payment could pay twice. It is the three steps
`lightning_status_requests` (reads the wallet: the open payments' ids,
grouped by their services, with a client of each), `fetch_lightning_statuses`
(asks each service of its own payments, holding nothing of the wallet) and
`apply_lightning_statuses` (keeps the answers, each only from the service
its payment names), which the browser runs apart so that a slow service
holds no wallet call up. The lookups are made eight at a time, the next as
soon as any is answered, so a service that does not answer holds a refresh
up for about one request timeout (30 s natively; the browser's own in the
browser) for each eight of its lookups, not one per lookup, and the other
services' lookups are made meanwhile. The answers are kept together once
all are in: the wait is then bounded by about that one timeout, which a
single slow lookup already costs, so keeping each service's answers apart,
in a save of their own, is not worth the saves it would add. In the
browser, `apply_lightning_statuses` keeps nothing, and returns the payments
as they are, unless the handle is live and storage holds the very keyfile
this session last opened or saved, as `lightning_payments(true)` checks:
a restore, a removal or another tab's save while the lookups were out
would otherwise be written over by the older state, even by an empty
batch, which can save to confirm durability. The service configured now has no part in it: a
withdrawal's id alone is what its service answers with the payment's
destination and status, so it is never sent to another service, which
could not follow it anyway, and a wallet whose configuration has moved to
another service, or names none, still follows its payments where they were
made. The browser asks the
service's terms and an address's the same way: `payout_client` reads the
service's URL from the network, and the request is made with nothing of the
wallet held. A refresh fails only
when no lookup was answered with a status accepted for its payment and
nothing changed: one good answer, even one that leaves its payment as it
was, makes it succeed beside lookups that failed. A status must name the
withdrawal and its amount. A payment is `Paid` only on evidence that verifies
against what it paid for: the invoice paid parses as one of the Lightning
network the terms named when it was paid (`LightningPayment::network`); for a pasted
invoice it is that very invoice, naming the amount or none; for an address
it names exactly the amount and, when it commits to a description by hash,
commits to the metadata it was paid under; and its payment hash is the SHA-256 of the
preimage given. The status says where it paid (`destination`), and that
is the address and metadata, or the very invoice, of the payment: two
addresses can share metadata, so an invoice that fits does not show the
payee, and a status naming another, or none for an address, is no evidence
of this payment (a pasted invoice is its own, being the very invoice paid).
A destination is read the same for a payment, the record a retry is matched
against and an address lookup (`lightning::destination`): without the
white space around it or a `lightning:` prefix in whatever letter case. Evidence that does not verify leaves the payment as it was
and is reported as a malformed answer. The answers are kept on a copy of
the wallet, which becomes the running wallet only once storage holds it:
saved, or read back after a save that failed (the refresh then still
fails, the state not being known durable). A save storage does not hold,
or that its caller stops waiting for, leaves the running wallet, and
everything it shows (the list, the browser's Activity, a retry under the
payment's intent), as storage is known to hold it. While it is not known
whether storage holds the copy (the caller stopped waiting, or storage
could not be read back), its revision is kept and the question is settled
by what storage holds before the next call that can save the wallet, as a
payment in doubt is: if storage holds the copy, the running wallet takes
its Lightning payments whole and its backup falls due, so no later save
moves storage back and the backup follows; while
storage cannot be read, or answers no keyfile that decodes, the question
stays open and that call fails. The
revision is counted on the running wallet before the write, so whatever
is saved next is a later revision than a keyfile the save left behind.
The
payer approves a routing fee cap in whole sats. For an open amount the cap comes out of the entered budget. A fixed invoice receives its signed amount and the cap is added to the debit. The cap is the service's quote (`POST /fee-quote`, `WalletService::lightning_fee_quote`), given the signed amount of an invoice that names one and the whole budget otherwise, and at most the terms' `fee_limit_sats`. The service makes it from its LND's read-only graph estimates, sending no payment or probe: the cheapest of the estimate to the payee and, for each of the invoice's first few route hints, the estimate to the hint's entry node plus the fees the hint's hops charge, worked backwards from the payee. Mobile and LSP-backed wallets are often reached only by a private channel, which the public graph does not know, so without the hints their payees could not be quoted. The service sends the payment under a fee limit of that cap, so the routing fee is the payer's, not the service's. The service returns unused fee reserve after settlement, rounding the actual fee up to a whole sat, and returns the entire debit on definitive failure. A coin that carries no cap (`WalletService::pay_lightning`, or a payer that sends none) is sent with no routing fee allowance: it is paid only over a route that charges none, and otherwise retried and returned. A retry under an intent must give the cap recorded with it, or fails as `IntentConflict`. Mutinynet
is a custom Signet whose BOLT11 prefix does not tell it from another
Signet, so the service's Lightning node and the receiving wallet must both
be configured for Mutinynet.

**Backups.** The payments are in the keyfile and its backup, and a `Paid`
state's invoice and preimage are the payer's evidence of payment, which
nothing else keeps should the service forget the payment or be gone. What
makes one copy of a wallet a later state of another (`Wallet::precedes`)
does not compare payment states, so a copy restored from the same backup,
still showing a payment `Sending`, could save more often and replace the
backup of the copy that learnt it was paid. So when `back_up` replaces a
backup that is an earlier state of the wallet, it first takes over, for each
payment both hold, the state the backup holds if it is strictly further
along (`LightningState::progress`) and one the service's word would move the
payment to (`yields_to`): `Paid` or `Refunded` there is never lost, and an
earlier copy's `Sending`, `Lost` or `Kept` never replaces this one's, which
the next refresh asks the service about anyway. It must be the same payment,
under the same terms (withdrawal, service, destination, amount, network,
request, refund, salt and intent), made in this wallet's history. A backup
opens only under the wallet's seed, so its own copy wrote it, and that copy
kept `Paid` only on evidence it verified; the evidence is verified again all
the same, as a status is (the invoice of the payment's network and amount,
under the address's metadata, its payment hash the preimage's SHA-256). The
merged state is saved before its backup is uploaded. A payment only the
backup holds is not taken: one made there is among its sent coins, which a
later state holds too, so its record, saved before the payment, is here as
well.

The trust is the operator's: from the payment until the Lightning payout or
the refund, the service holds the coins, and its word that it paid is
checked only as far as the preimage goes. In this demo the operator also
runs the publisher, which signs the receipt the service pays on.

What the wallet holds is a record that its coin was committed to those exact
instructions: the coin's recipient and the note sent with it, kept with the
payment (`Wallet::note`). Revealing the coin's blind lets a third party
verify that the recipient opens under the service's published identity;
verifying the Lightning destination and terms needs the exact note bytes,
refund request included. Neither shows that the Lightning payment settled,
and the operator still controls that payment. The salt keeps the note, and
so the address and blind, unguessable even for a destination of few
possibilities. Publishing the service's identity exposes the service's own
balance to a guess its refund recipients can check
([API](../API.md#lightning-payout-service)), not a payer's identity or
balance; a payer who discloses its payout note discloses the instructions in
it.

The CLI pays Lightning with `wallet withdraw --to <address or invoice>
--amount <sats> [--intent <name>]`, taking whatever details the address
gives. It asks the service for a fee quote first, with the signed amount of
an invoice that names one, which must be `--amount`, and `--amount` itself
otherwise: a fixed invoice's payee receives its amount and the cap is added
to the debit; for a Lightning address or an amountless invoice `--amount` is
the whole budget, the payee receiving it less the cap. It prints the
recipient amount, the cap and the most debited, and that the cap's unused
sats come back, before paying. A quote it cannot get fails before anything
is spent. A retry under an `--intent` the wallet already holds a payment of
takes that payment's recorded cap instead of a new quote, so it pays under
the same terms (or is refused as other terms would be). `wallet
withdrawals` lists the Lightning payments with the withdrawals, refreshed.
The bridge and the payout service are asked apart: a network with no bridge
still lists its Lightning payments, and a bridge that cannot be reached is
reported after them. Everything the keyfile holds is listed, as last known
where it is not refreshed; the command then fails after the listing, with
the bridge's error or, when the Lightning payments could not be refreshed
(the service out of reach, or the wallet not saved with its answer), that
one, so a script does not take a stale listing for a current one. The bridge's withdrawals are refreshed only with
the bridge named; Lightning payments still open are refreshed at the
service each was made through, with or without the payout service named,
since each names its own.

## Faucet

`glass faucet` (`crates/cli/src/faucet.rs`, `[faucet]` in the config) is a
wallet run as a service that gets new users their first coins. On its first
start it creates its keyfile (`<data_dir>/wallet/wallet.bin`) and mints `total`
into it once and never again, so `total` is all it can ever pay: unbacked
demo issuance, exactly like `wallet mint`, so its coins are worth nothing
unless something outside the protocol stands behind them, and nothing but
that setting limits how many a faucet operator creates. A
keyfile format bump leaves that keyfile unreadable like every other wallet's;
since it held demo coins only, the faucet then moves `<data_dir>/wallet` (the
token secret and its records with it, so tokens issued before no longer
verify and every account may sign in again) to `<data_dir>/wallet.bak-<unix seconds>` and starts afresh,
as the node does with a data directory it cannot resume (`Wallet::keyfile_is_older`),
under a lock on `<data_dir>/faucet.lock` so two starts cannot both do so. All of
this stays inside `data_dir`, so the faucet needs write access to that
directory only, not to the one above it.
Only the keyfile's leading format tells older from corrupt: corruption that
leaves it intact stops the faucet, corruption of that one integer cannot be
told from an older version, and either way nothing is deleted.

It then pays social logins — GitHub or X, whichever have their OAuth client
id and secret configured — at most once a day (UTC), during one **campaign**:
`campaign_days` days (fourteen by default) from `campaign_start`. The limit
is on the login (the provider and the account's id there), not on the wallet
paid, and it is kept without the faucet learning which login a claim is.
Outside the campaign no sign-in is taken and no claim paid, and a faucet
with a login provider does not start without one.

**Claim tokens.** An account signs in once. The sign-in pays nothing: it
enrols the account for the rest of the campaign and entitles one wallet to
its claim tokens, and a claim is a token redeemed with a payment request and
no sign-in. There are two kinds. The **first token** is paid `first_amount`
(by default the same as `amount`) on any day of the campaign, once. A **day's
token** is paid `amount` (₿ 100 by default) on its own day, and a sign-in gets
one for each day after it. So an account that signs in on the first of
fourteen days can be paid `first_amount + 13 × amount`, and one that signs in
on the eighth `first_amount + 6 × amount`: someone who joins late loses the
days they missed and nothing else. The first token is what the app claims
straight after the sign-in; it is not tied to that day so that a claim the
faucet could not pay then (busy, or out of coins) is not lost.

The faucet's token issuer name is `[faucet] issuer`, defaulting to `[faucet]
url` without trailing slashes. When moving its HTTP service, set `issuer` to
the original name and change only `url` (the OAuth callback base) and `app`
(the faucet page receiving the callback). Both `/status` and redemption use
that stable issuer name. Existing seed-derived requests, recorded enrolments
and token challenges then remain identical, without changing token bytes or
persistence formats. Changing the issuer name during a campaign instead
invalidates that compatibility.

The web UI opens the separate faucet page from its wallet tab. It retains
keys, claim tokens, receiving requests and durable ask state in the wallet;
the faucet page relays selected actions and public login outcomes. Where the
faucet takes direct claims (staging, and main with social login enabled) the
connected page shows the direct visitor's claim form with one of the wallet's
receiving addresses filled in, and claims to it as a direct visitor does, with
claim keys of the faucet page's own. See
[the web faucet](../web/README.md#the-faucet) for tab recovery and deployment.

The tokens are Privacy Pass privately verifiable tokens
([RFC 9578](https://www.rfc-editor.org/rfc/rfc9578), token type `0x0001`: the
P-384 VOPRF of RFC 9497) through the `privacypass` crate, a pre-release
pinned in the workspace. Issuance is blind: the faucet signs token requests
it cannot later match to the tokens redeemed, so a claim shows that some
account enrolled and not which. A standard token carries no metadata, so
what a token is for is carried by its key: the first tokens have one signing
key and each day its own, all derived from the faucet's token secret, and
`/status` publishes them (`token_keys`: the first tokens' key under day `0`,
then one for each day from the campaign's second). A day's token verifies
only under its own day's key, so unused days expire by themselves.

The code is in four parts with narrow interfaces
(`crates/cli/src/faucet/tokens.rs`, and `crates/wallet/src/faucet_tokens.rs`
for the wallet's side):

- **Joining** turns evidence of an account into a *nullifier*:
  `HMAC-SHA256(token secret, provider, account id)`. The OAuth logins
  below end here, and any other proof of an account would. The account id is
  used for this and kept nowhere.
- The **issuer** knows nullifiers and token requests, not how a nullifier was
  earned. It records, against the nullifier, the day of the sign-in and the
  SHA-256 of the wallet's token requests
  (`<data_dir>/wallet/issued.json`, written before the login is answered),
  and signs requests on record whenever they are presented (`POST /tokens`).
  The same wallet signing in again is let through to the same tokens and
  another wallet's requests are refused, so an account's claims go to the
  wallet it signed in from for the whole campaign. A new account needs a
  place (see Enrolment below).
- The **redeemer** knows tokens, not accounts. It checks a token under the
  first tokens' key or today's, and this faucet's challenge, and holds its
  nonce in memory while the claim waits to be paid. Just before the coin is
  made it writes the nonce out as being paid, with the payment the coin will
  be (its id in the faucet wallet's history, and its payee), and once the
  coin is made as spent (`<data_dir>/wallet/spent.json`: the first tokens'
  nonces for the campaign, today's, and the claims being paid; one write at
  a time). A second claim with a token
  still being paid is told so (`pending`), apart from one already paid
  (`spent`), so a wallet retrying after a lost answer keeps its token.
  The day it keeps nonces for only moves forward: a claim that read the
  clock before midnight and arrives after cannot bring back the day
  before and forget the new day's spent tokens. A claim that pays nothing (the faucet holds too
  little, the wait ran out, the request cannot be paid) releases the token
  for another try.
- The **wallet** derives each token's nonce and blind from its seed
  (`faucet token key = H(0x11 ‖ seed)`, then
  `H("glass faucet token" ‖ part ‖ key ‖ issuer ‖ slot ‖ day ‖ day key)`,
  the blind hashed to a P-384 scalar), where the slot is the provider's name
  and a first token's day is `0`. One wallet therefore always makes the same
  request of a faucet for a provider and key, which is what lets a restored
  wallet fetch its unspent tokens again with `POST /tokens` and no sign-in:
  not knowing when it signed in, it sends a request for every published
  key, and the faucet answers those of the sign-in it has on record, saying
  which day that was. It checks each response's proof against the published
  key before it keeps a token. The web app keeps the finished tokens in the
  browser, not in the keyfile
  ([the faucet in the web app](../web/README.md#the-faucet)).

**Enrolment.** `enrolment_cap` is how many accounts may enrol in all, across
providers. `enrolments_first_day` and `enrolments_per_day` pace it: that
many places on the campaign's first day and that many more each day after,
and a place nobody took is still there the next day. An account that finds
today's places taken is told to come back tomorrow (`?faucet=later`); once
the cap is reached, that the campaign is full (`?faucet=full`). Nothing is
kept for this beyond the record of who enrolled, which already has each
sign-in's day. With a cap, the most the campaign can pay in claims is
`enrolment_cap × (first_amount + (campaign_days − 1) × amount)`, known before
it starts. One person with an account at each provider enrols twice: the
faucet cannot tell that two accounts are one person's.

**What the faucet can pay.** `total` is minted once and is the whole pool.
`welcome_budget` is the most welcomes may pay out of it, an even share
released each day of the campaign (what a day leaves is there the next; all
of it once the campaign is over), and the faucet keeps what they have paid
in `<data_dir>/wallet/welcomed.json`. A batch is counted there, and the
count written out, before it is paid, and taken off again if no coin was
made: a count that cannot be written pays nothing, so a failed write or a
restart can leave the count too high and never too low. A welcome that would pass the day's
share is refused as if the faucet were empty, though an address already
paid can still have its proof recovered. So with
`total ≥ welcome_budget + enrolment_cap × (first_amount + (campaign_days − 1) × amount)`
welcomes cannot eat into what claims are owed. Nothing checks that
inequality: it is the operator's to set. A faucet meant to hold a fixed
pool needs a wallet of its own made with that `total`; one made earlier
keeps what it was minted then.

**The end.** When the campaign is over the faucet deletes the token secret,
`issued.json` and `spent.json`, from memory and from disk, and never makes
them again for that campaign: on the first request or five-second tick
after the last day, or at its next start. The records are closed before
their files are deleted, so a sign-in or claim that began before midnight
writes nothing afterwards. The deletion counts as done only once it has
run to its end, so one cut short (the request that began it went away
while it waited) is finished by the next tick or request. Without the secret the nullifiers
cannot be tested against an account id, so nothing is left that says who
enrolled, and no token verifies. The faucet keeps running: welcomes are
still paid from what is left of their budget, and proofs of payouts already
made are still delivered and recovered.

What this does and does not hide. The faucet cannot link a redeemed token to
the sign-in that issued it, beyond what timing and network addresses show:
the first claim follows its sign-in at once, from the same browser, so that
one is linkable by timing; later days' claims come with no sign-in. A first
token says only that it is some enrolled account's first claim. A
redemption does carry the wallet's payment request, so the faucet sees which
address it pays, as before; what it no longer sees is which account that
address belongs to. `POST /tokens` answers anyone who presents requests on
record, but the responses complete into tokens only with the blinds, which
derive from the wallet's seed. One wallet's requests are the same for every
account of one provider, so a wallet claims once a day per provider, and
two accounts of one provider signing in from one wallet show the faucet that
they share a wallet. The token secret
(`<data_dir>/wallet/tokens.key`, 32 random bytes made when the campaign is
first configured, never logged) keys the nullifiers and derives the token
keys: whoever reads it can mint tokens and test account ids against
`issued.json`. The `privacypass`, `voprf-ng` and `p384` crates the tokens
rest on are unaudited pre-releases or carry no audit this project knows of.

**Sign-in.** A sign-in is the OAuth 2.0 authorization-code flow with PKCE and
a `state` (the `oauth2` crate), started from the app with the wallet's token
requests, the first token's and one for each day left after today (`GET /login/{provider}?tokens=&first=`).
`first` is the day the requests were made on, which must be today (UTC). In
the ten minutes after midnight it may also be the day before, for requests
made just before it: that is as long as a login lasts. Any later, a sign-in
naming yesterday would be signed today's token along with the first, a day's
amount more than a sign-in today is owed, so it starts no login
(`?faucet=request`). The faucet keeps
each login under way in memory
(its `state`, the token requests and the PKCE verifier; ten minutes, at most
10 000, a new one beyond that dropping the oldest, so a flood of logins cuts
others short rather than locking everyone out) and sets the `state` as an
HTTP-only `SameSite=Lax` cookie, `Secure` when `[faucet] url` is https.
GitHub is sent `prompt=select_account`, so it shows its account picker and a
browser signed in to one GitHub account, which GitHub would otherwise pass
straight through, can choose another. X's authorization page documents no
such parameter, so switching X accounts means signing out at X first. It
exchanges the code, reads the account's stable id and creation date from
the provider's user info (GitHub `id` and `created_at`, X `data.id` and
`data.created_at`), puts the requests on record under the account's
nullifier, and sends the browser back to the app, which fetches its tokens
and redeems the first.

**Account age.** With `[faucet] created_before`, an account must have been
made before that date to sign in. The faucet reads the date the provider
reports, as a UTC day, and turns an account made on or after the cutoff
away before anything is put on record (`?faucet=young&before=`); a provider
answer without a date fails the sign-in. A fixed date, unlike a minimum
age, cannot be met by waiting: an account made once the campaign is known
is never paid. It does not stop someone who already holds many older
accounts, or buys them. The faucet has no other measure of an account, and
it offers only providers whose user info carries the date. The date is used
for this check and kept nowhere.

**Claims.** `POST /redeem` takes a token and a payment request naming the
network's courier, checks the token, and pays the request what its kind is
worth with
`pay_deferred`: the payout is preconfirmed before the answer. This path
performs no courier upload while preparing or
settling a payout, and does not hand over pending coins. A background step
every five seconds publishes payouts a failed submit left behind and ratchets
on the sigil once it lands. The separate delivery worker uploads the finalised
proofs and retries failed deliveries without holding the wallet lock across
courier calls.
A wallet signs one sigil at a time, so a claim arriving while the last payout
is still landing waits for it, up to two minutes, with its token held in
memory only: a restart during that wait does not count it.

**Balance.** `/status` gives the faucet's balance without waiting for the
wallet, from a copy the faucet keeps, which welcome admission also reserves
against: the balance the wallet has committed to its keyfile
(`WalletService::committed_balance`: what storage holds), never one only its
memory holds, and the copy as it was while nothing is known committed (storage
unreadable after a save that failed). The copy is read again after every payout
and at the end of every background cycle, which publishes what payouts left,
ratchets, and pulls the faucet's courier for coins sent to its own request:
once, whatever each step returned and whether or not a ratchet is still pending.
Each step can save: a pull can save a coin and then fail to fetch a later entry
of the mailbox, and return that error, and a publish can save the debit of a
payout whose own save failed while its sigil has yet to land.

The wallet saves a coin before it publishes it, and the faucet can be stopped
anywhere in between, so the token is on record before the coin is. Holding
the wallet, a claim first writes its token out as being paid, naming the
payment its coin will be: the next id in the wallet's history, and the payee.
A token that cannot be written is not paid (`failed`), and keeps. Then the
coin is made, and the token written out as spent; a claim that made no coin
takes its entry back before it releases the wallet. When the faucet starts,
before it pays anything, each claim still on record as being paid is settled
against the wallet's history: if the payment it names is there, the coin was
made, the background step publishes it, and the token is spent; if not, the
token is free again. Either way a claim cut short by a restart is paid once:
its retry finds the token `spent` and the coin on its way, or is paid as if
for the first time. If that settlement cannot be written the faucet does not
start. A client that leaves during the wait does not cancel the claim: it
runs to the end, paid or released.

Both listeners are served as the node's services are
([HTTP API](../API.md)): a connection that takes over 30 s to send the head
of a request is closed, and a request that takes over 60 s is answered
`503`. `POST /redeem` alone has three minutes, the two it may wait for a
payout and one for the payment. That limit ends the answer and not the
claim, which runs on as it does when a client leaves.

A sign-in spends the account's enrolment on the token requests it was started
with, and a user already signed in at a provider that remembers their
consent has little in the way: GitHub stops at its account picker, which one
click passes, and X may pass the login with no page at all. So two checks
keep another site from spending a user's enrolment on its own wallet. The `state` cookie refuses a callback in another browser
than the one that started the login: an attacker cannot start a login for
their requests and have a victim finish it. And `/login` refuses a browser
whose `Sec-Fetch-Site` is anything but `same-origin` or `same-site`, so a
link or redirect from another site, or a URL pasted into the address bar,
cannot start one in the victim's browser. Neither helps with a browser that
sends no `Sec-Fetch-Site` (older than Chrome 76, Firefox 90 or Safari 16.4),
which is let through, nor with a page on the faucet's own site that starts a
login for requests not its user's: the faucet never shows which wallet a
login is for, and trusts the app to start one only with the requests of the
wallet it runs. The separate faucet page therefore accepts its opener only
at the deployed `faucet_wallet_origin` (its own origin if unset), before any
state or login message is processed. The fragment's claimed wallet origin
must match that configuration; it does not establish trust. Locally, `localhost` and `127.0.0.1` are different sites, so
the app has to be opened on the faucet's host.

What the faucet keeps about users, until the campaign is over, is `issued.json` (for each account
enrolled, its nullifier, the day it signed in and the hash of
the token requests it was issued for) and `spent.json` (the spent nonces: the first tokens', and today's; and for a claim being paid, its nonce, its payment's id and its payee), both written atomically under a
lock like the keyfile. Neither names a provider or an account, and the only
wallet named is the payee of a claim being paid, in `spent.json` until its
coin is made or given up (the keyfile's history holds every payee for good); a
provider's account ids are not secret, so `issued.json` is only as private
as the token secret beside it. The faucet pays only requests naming
its own courier (`[faucet] courier`), since the delivery worker posts the
coin's finalised proof to the courier its request names. The limit holds per login,
so it is as strong as the providers' account creation: anyone with many
accounts claims many times. Client secrets come from the config file or the
environment (`GLASS_FAUCET_<PROVIDER>_SECRET`), never the command line, and
the faucet logs neither them nor tokens. Its keyfile is an ordinary
unencrypted wallet: whoever reads it spends what is left. Its wallet keeps no
[backup](#backup-and-restore) at the courier (the faucet never calls
`back_up`): the keyfile on the server is the wallet, and a backup, growing by
a coin, a ratchet and a history row each payout, would pass the courier's
1 MiB within some 4,000 claims.

**Welcomes.** With `[faucet] welcome_addr`, the faucet also pays each new web
wallet `welcome_amount` (₿ 5 by default), asked by the wallet app's server
(`web/server.js`, see [its captcha](../web/README.md#captcha)) for each wallet
it lets be made: `POST /welcome` with the wallet's payment request, on a
listener of its own that binds only a loopback address (the faucet refuses to
start otherwise), apart from the public API a proxy serves. The faucet checks
the request as a claim's (this network, its own courier, no other amount) and
queues it. Welcomes are keyed by the request's mailbox `H_addr(Q, b)`. A retry
for a mailbox already queued is accepted without another entry; a retry for
a mailbox in persisted sent history is accepted without
another payment (a previous claim's payout also counts), and schedules re-delivery
of that mailbox’s existing transfer proofs. Settlement includes previously
Delivered transfers on this explicit request: a courier acknowledgement does
not establish that the recipient received the coin, and its proof may have
expired while the recipient was offline. Recovery reuses the transfer and coin
identifier, never creating another coin or sigil. A proof is built from the
current account state when first prepared; it need not match the first delivery's
bytes after a later payout. Within one recovery request, each prepared proof is
retained across failures, and each successful transfer is removed independently.
Retries during an active recovery coalesce without restarting completed transfers
or resetting its budget. The batch keeps only the transfers selected when that
recovery starts; later payouts to the same mailbox follow normal delivery.
Requests coalesce by the signed request's mailbox `H_addr(Q, b)`, not its
address `b` (at most 1,000). A request ends after twelve upload rounds
or two minutes from its first HTTP upload, whichever comes first, releasing
capacity even when the courier keeps rejecting uploads. A queued request does
not spend attempts or expire while waiting for its first turn. Each active
recovery schedules its next attempt at least five seconds after the preceding
attempt finishes; another mailbox's request cannot advance that schedule.
Ready recoveries run before the normal backlog, ordered by their own due times.
Recovery gets a turn that starts uploads for up to five seconds per pass,
allowing an in-flight upload to finish. Normal delivery yields after five
seconds only when a recovery is due and not in preparation-only backoff;
otherwise it drains without that turn limit. Readiness is checked once when
that normal turn first reaches five seconds; the result is cached for the rest
of the turn, so remaining uploads do not repeatedly lock the welcome queue or
rescan recovery maps. A cheap generation check yields to newly admitted
requests without another scan, after finishing any in-flight upload. Pending, Confirmed and DeliveryFailed payouts always use normal
delivery, even when their recipient has queued recovery. Recovery selects only
already Delivered transfers. Waiting for a wallet lock, building a proof, or
skipping an upload when the turn ends spends no upload round and starts no
execution deadline. A round counts only if at least one HTTP upload begins.
Proof preparation has a separate failure limit: twelve failed preparation-only
rounds or two minutes from the first actual preparation error, whichever comes
first. Such failures remove the recovery when that limit is reached and do not
constrain ordinary delivery during their backoff. A wallet-lock wait or skipped
turn with no preparation error spends neither budget.
The worker rechecks expiry before each transfer and
again just before its upload, including after waiting for the wallet lock.
An upload already in flight is allowed to finish and have its result recorded;
no further uploads start for the expired request. Another explicit request can
retry the existing coins.
Failed recovery uploads leave an already Delivered transfer Delivered, and
repeated acknowledgements neither save the keyfile nor emit another
PaymentDelivered event. If saving
a delivery transition fails, its prior status is restored so a retry can save
the transition and emit the event once.
The set is in memory, so a restart before re-delivery needs another request.
A dedicated delivery worker wakes immediately for recovery and also retries
five seconds after the previous pass completes, without catching up missed timer
ticks. It uses `WalletService::deliver_shared_observed` to prepare each proof under
the wallet lock,
releases the lock for the courier call, then briefly reacquires it to persist
the result. Account settlement and welcome batching run separately, so slow
recovery uploads do not hold up claims or new welcomes. A payout not yet
finalized stays with ordinary delivery; an earlier finalized coin can be delivered
while a later sigil is pending. The faucet keeps its
sent history's payees and queued addresses as sets beside the queue, under
the queue's own lock,
so a welcome is checked and queued without waiting for the wallet, which a
payout holds across its network calls. A batch moves its payees from the queue
to the set under that lock, and a claim's payout adds its payee before it
releases the wallet; a batch also skips any queued payee a login has paid
since. Concurrent requests and a payout crossing the checks cannot pay twice. Deduplication uses
the request's mailbox, not the request text: changing its memo does not bypass it. It is not
keyed by the address alone, which anyone can name in a request signed under a key of their
own; such a request is another payee, and neither pre-empts nor reads the welcome of the
wallet whose address it names. The existing sent history
preserves the decision across restarts, including pending publication and
failed delivery. An unpaid queue lost on restart can be requested again. This
is per request mailbox `H_addr(Q, b)` and per faucet wallet lifetime, not per
person; any earlier payout to the mailbox, a claim included, suppresses a
welcome, but claim tokens are each paid regardless; resetting the
faucet wallet resets its history. It cannot tell
the app from a script: the server's limit (three wallets a day per client
address, then a proof-of-work captcha) is the only one for creation;
welcome retries always require a proof-of-work challenge without consuming
free creations. These are speed bumps. The queue holds at most 1,000; beyond that it refuses, and also when
the faucet holds less than this welcome and every one queued before it, so
a `202` reserves its coins. The background step pays the queue, up to 100
payees on one sigil and no more than the faucet holds (`pay_deferred` takes many
recipients; each gets its own coin, whose finalised proof the delivery worker
uploads after the sigil lands), whenever no payout is
landing and no claim is waiting (claims go first): at once when a welcome
arrives while none is, else as the last payout lands. So a burst of sign-ups
costs one sigil per landing, not one each. Claims are not reserved for: if
they leave the faucet unable to pay one welcome, the queue is dropped
unpaid, as is a batch whose payment failed before it made a coin; and the
queue is in memory only, so a restart drops what it held. Each welcome grows
the faucet's keyfile as a claim does (a coin and a history row, and a
ratchet per sigil), so a courier backup of it, which the faucet does not
keep, would pass the courier's 1 MiB within some 4,000 payouts, welcomes
and claims alike. A faucet with welcomes needs no login provider.
The browser saves its welcome address locally; restoring a wallet in another
browser or clearing site data can issue a different address and receive another
welcome. This is not a per-wallet issuance limit.

The browser discovers support in the background: faucet `/status` supplies
configured login providers, while the app server's `GET /welcome-retry` reports
whether welcome submission is configured. These checks are independent and do
not carry a wallet request. An unsupported action stays hidden. The web wallet
lists the faucet among Request's contacts; on a welcomes-only faucet, Ask
Faucet there (or Retry on a failed or queued ask's row in Activity) submits the saved
address directly through the app server's challenged `/welcome-retry` route,
without checking balance or queue eligibility. The faucet answers a wallet
it has already paid by delivering the existing proof again, without issuing
another coin, so the same button recovers a payment whose proof a restored
wallet never got. Once a wallet has seen its welcome there is no button for
this. Instead, a welcome ask the faucet took whose payment has not shown
after three minutes is submitted again once by the wallet itself, through
that route, and not a second time: a payment that never comes costs one more
request. A sign-in's ask is not submitted again this way, because its
receiver is its own and the welcome route would treat it as a new wallet.
The one try is spent once it holds the cross-tab submission lock, even if it
then fails before its ask is saved; a try that finds another tab submitting
has asked nothing and is made when that tab is done. Under the lock the
stored ask is checked again, so a second tab that has not yet seen the first
tab's try makes none.
Configured GitHub and X
claims are a button each on the same page, including when no captcha/welcome
route is configured.
The faucet decides whether a welcome submission queues a first payment, reuses
a pending payment, or recovers an already Delivered proof. Refusals distinguish
empty, full, invalid request, disabled service and unavailable service; they do
not promise a retry will succeed in a minute. Hard request/configuration errors
hide the welcome action until capabilities are checked again.

Welcome acceptance includes `payment_status`: `new` (newly queued),
`pending` (already queued, or made with a proof not yet delivered) or
`redelivering` (delivered, proof re-delivery scheduled). These describe
admission under the welcome queue lock, not recipient receipt. An ask's
purpose, admission status and payment identities are separate: a `new`
response always means a new admission, even if the browser remembers an old
claim or recovery at that address.

The optional `payment_coins` field lists every exact coin identifier the
faucet has already paid to the request's mailbox. The cache is rebuilt from
saved sent history and read under the admission lock without waiting for the
wallet. The list covers all payout kinds, not proof of welcome/claim
provenance. An empty list means no payout existed at admission; an absent
list means the identities are unknown. Lists above 10,000 coins are omitted
in full rather than truncated. The app server and client validate the
complete list before using it. This additive HTTP metadata changes no
signing, keyfile, consensus, or protocol encoding.

An ask of the faucet does not create an Activity transaction: the web wallet
keeps it in the browser as an Asked Faucet row (Queued, Recovery requested,
or Not queued with the reason). A queued ask whose payment has not shown
after those three minutes, or that the wallet has already asked again by
itself, reads No payment yet and says the payment has not arrived, on the
row and on the Faucet's pane, so a stalled ask does not look like one still
on its way; Retry stays beside it. With exact targets, `redelivering` keeps the row as Recovery
requested, with Retry available, and does not establish receipt: recovery can
fail or expire. Ask Faucet, the wallet's own retry of a stalled ask and
Retry recovery use the same challenged `/welcome-retry` route. Recovery settles only when every exact
target coin is credited, including proofs the wallet already held when
asking. A completed daily claim cannot replace a different missing welcome
proof. A preconfirmation alone does not settle recovery. Successful recovery
of a welcome ask records `welcomed`, preserving an existing welcome time.
If targets are absent, malformed, or omitted because the set is oversized,
the app cannot track completion. It clears the pending ask and shows a
non-crediting notice that proof redelivery was requested but the faucet did
not identify its coins. It neither records a welcome nor creates a received
transfer from that acknowledgement. An older saved recovery row without
targets is acknowledged the same way on load, without another request or
captcha. Previously cached identities and arbitrary received payments cannot
establish that the current recovery completed. Known-target recovery keeps
the exact-proof requirement above.
A failed settlement save (the welcome marker or the row's removal) reports
its own error for that ask and keeps the row and its return record. It cannot
replace an unrelated error such as an unsaved OAuth result, and that ask's
later settlement or removal clears it.
Acknowledgement notices preserve unrelated errors, including unsaved OAuth
results. A failed acknowledgement save retains its row and reports its own
error; a successful retry replaces only that error with the acknowledgement.
Amount-backfill failures belong to the affected ask: saving its amount or
removing its row clears the warning. Acknowledging that same recovery may
replace its amount-save warning, while errors for other work remain visible.
An accepted legacy reply with neither a status nor target identities, or
with `pending` but no target list, is likewise acknowledged without leaving
a permanently pending row. The notice confirms acceptance, not coin receipt.

Welcome and recovery reuse the saved faucet request. Each provider instead
keeps one unpaid claim receiver under `glass_faucet_claim_request:<provider>`,
separate from the welcome and other providers. The wallet lock covers its
read, network/ownership check, issuance and cache write. Retrying an unfinished
claim preserves its request, creation time and original payment baseline while
rotating the OAuth attempt ID. Existing isolated Activity requests can seed the
cache after upgrade, and a failed Activity write or row removal does not lose
the cached receiver. A successful SDK issuance whose cache write fails remains
available for the next write attempt in that tab. SDK receipt or preconfirmation
retires the receiver; a later logical claim gets a fresh one, so an additional
late payment cannot settle its replacement. All requests name the network
courier without changing the saved welcome request. These are ordinary SDK
requests and change no signed or keyfile format.
A pending welcome or another provider's sign-in keeps its own Activity row
when a sign-in starts, and every retained ask is reconciled. A delayed welcome therefore
cannot settle a cancelled sign-in, in either payment order or after reload.
The canonical welcome address still controls welcome provenance and Send's
single Faucet contact. Request receives every retained ask and shows each
welcome or provider's status independently; a newer failed sign-in does not
hide a queued welcome or change its Retry welcome action. Provider discovery,
receiving-request validation and button labels share one supported-provider
catalog.
Generated Faucet contacts are kept only for the active welcome, outstanding
asks and the current twenty-transfer Activity view. Cleanup waits for a
successful history read for the current wallet and generation, preserving
visible payment labels while history is loading or unavailable. It prunes once
per successful snapshot, keeping asks present when that read began so settlement
cannot discard a label before Activity's delayed receipt refresh. Paid claims
that leave Activity and earlier wallets' generated labels are pruned; edited
names and contacts with a saved payment request remain under user control.

Each attempt snapshots the wallet’s full SDK history after opening, rather
than the visible Activity cache. Settlement reads full SDK history for retained
asks that can still settle, including failed isolated sign-ins whose delayed
payment may arrive. Ambiguous legacy provider asks without exact recovery
targets cannot settle and do not trigger snapshots. Reconciliation waits
for a snapshot bound to the active wallet; persisted Activity rows are display
cache only and never count as receipt evidence. Receipt, incoming-mail,
balance and wallet-reload events refresh that snapshot even when the latest
twenty Activity rows remain unchanged. Publication/backup events do not trigger
that refresh. A failed snapshot read shows a payment-check error and retries
on focus or reconnect even when Activity is unchanged; success clears only
that read's error. Background history failures preserve an existing faucet
error, including a failed OAuth-result save. Dismissing a history error keeps
the unchanged failure dismissed across wallet events and return retries;
a different failure can still appear. A successful snapshot, wallet replacement,
or removal of the last settleable ask clears that dismissal.
Recovery also reloads when its target identities arrive,
even if the proofs arrived before the response.
Payments retain their coin identity when
their preconfirmed row becomes a received transfer, so an earlier payment
already in the wallet’s history cannot settle a later ask as Activity loads
or changes rows. Only removing the same welcome
attempt after observing its payment records the welcome time, including a
recovery answered by its exact proofs. A paid sign-in claim settles its own
ask without stamping `welcomed`. Older saved asks may still share an address.
When several such asks can own a payment, the app waits for exact recovery
targets instead of guessing from its amount or arrival order. All recovered
coin identities are excluded from the other same-address asks. Ambiguity
remains recorded even after an overlapping ask is acknowledged or removed;
restoring an older provider marker without its row cannot establish that
its shared address was exclusive. New sign-in markers record their isolated
receiving address. These optional fields affect browser UI metadata only.
When an ambiguous accepted welcome observes a newly credited coin, the app
reads `POST /welcome-status` for exact sender targets and settles only when
every target is credited. Its endpoint shares the configured captcha API's
origin and path prefix with welcome retry; without that configuration it uses
the same-origin status route. Each public lookup first solves a single-use
ALTCHA challenge with the existing worker. Its signed data binds the request,
and a separate HMAC domain prevents welcome-admission proofs from authorizing
lookups. Invalid, expired and replayed proofs disclose no targets; the proxy
does not contact the private listener until verification succeeds. Bounded
replay tracking refuses lookups when full instead of evicting live proofs.
This adds work per lookup and does not verify wallet ownership: a lookup needs
a valid signed request, which carries its mailbox opening, and a solved
challenge, and anyone holding such a request can then read the targets for
its mailbox. Knowing the address `b` alone is not enough.
Inspection admits no payment, requests no redelivery, and spends no free
creation. It is deduplicated by observed coin
identities; reconnect or focus can retry a failed read. Dismissing a lookup
failure keeps the same ask's unchanged error dismissed across those retries;
a different error remains visible, and success clears the dismissal.
Inspection failures preserve an unrelated existing faucet error, including an unsaved
OAuth-result warning; inspection recovery cannot clear that unrelated error.
A newer inspection
supersedes older replies and queued writes, so a delayed response cannot shrink
known targets or replace a newer result with an old error. A successful
inspection clears an earlier failure belonging to that ask even when newly
received coins changed its evidence key, while unrelated notices remain.
Unknown, malformed
or oversized targets retain the row with a visible error. A failed target save
reuses the read identities when storage recovers. An older faucet without the
read-only endpoint remains safe: an explicit welcome retry can still obtain
exact recovery targets. Targets are the payouts the faucet's sent history
records to this request's mailbox. They identify payouts, not their purpose,
and do not establish receipt: recovery settles only once this wallet has
verified and credited every listed coin; a legacy claim can have
suppressed the separate welcome payout. Welcomes are deduplicated against
every earlier payout to the mailbox, claims included, so recovery of an older
shared request does not promise another welcome. Claims are not deduplicated
that way: each valid claim token is paid on its own, and several can pay the
same mailbox.
Request acceptance or a duplicate proof creates no additional received entry.

Welcome provenance is saved separately from contact labels as
`{ address, created }` in the wallet-scoped `glass_faucet_welcome` metadata
entry. The same bound wallet transaction saves it before removing the ask;
a failed marker write retains the ask, and a failed row removal preserves
the already saved time for retry. An existing time is retained only for the
same faucet address. Cross-tab storage events and reloads hydrate this entry.
The browser-wide contact map and any legacy `welcomed` annotation there are
not authoritative, so a stale contact edit cannot erase the marker. Wallet
replacement cleanup and pinned-network scoping apply to it like the other
owned metadata. Keyfiles, proofs and payment encodings are unchanged.

A sign-in's public ask and attempt ID are saved in that tab's `sessionStorage`
before leaving, alongside the shared Activity row. The callback outcome
updates only the matching attempt. The public callback query stays in the
URL until the Activity update succeeds, allowing a failed write followed
by reload to replay the outcome without another sign-in. Successful handling
removes the callback parameters while keeping unrelated query values and
the fragment. Before a replacement starts, the app first saves any pending
callback through the same return processor. A failed callback write leaves
the old query and marker intact and prevents replacement; if the callback
saves but the replacement row fails, the original row retains its result.
If its row disappeared, the saved public ask can restore it; without a
matching saved ask, the outcome remains visible
as a notice. A return owned by that tab can mark its unfinished attempt
interrupted; an unrelated tab does not invent a failure.
An error saving the callback stays visible if another tab denies a new ask
the submission lock. Only an operation already saving that same outcome
suppresses the earlier save's error and takes responsibility for reporting
its own failure; an informational lock-contention notice cannot replace it.

With a complete Web Locks API, a separate faucet lock serializes preflight and
HTTP submission across tabs. Other tabs probe it and wait for release before
offering retries; a live welcome is not labelled interrupted merely because
another tab is idle. Closing the submitting page releases the lock. The lock
does not cover time spent at an external sign-in provider, whose completion
the app cannot infer. When no submission is active, an unanswered sign-in
offers explicit Restart from a typed address, bookmark, new tab or mobile
handoff too, with a warning that the original sign-in may still be open.
An interrupted welcome offers Retry against the same saved request and
idempotent route, even when its return marker is gone. If Web Locks are absent
or incomplete, faucet submission is unavailable: the app shows guidance to
use HTTPS and an up-to-date browser, hides Ask, Retry and Restart actions,
and refuses the operation before preflight, saving an ask, or making an HTTP
request. Existing wallet proof receipt and ask reconciliation continue.
Errors before the row can be written are shown to the user. Permanent request
or configuration refusals hide welcome actions until the next capability
check, without hiding working sign-ins. Queued asks can still outlive their
server’s queue: the read-only status route identifies existing payouts but
cannot confirm that an unpaid queue entry still exists. Re-admission needs
another explicit challenged ask. They keep Retry in Activity and the submission actions on
Request after the submission lock is released, including after reload.
Retry welcome uses the same saved address; a queued sign-in lets the user
choose a provider again on its same unfinished receiver. Other providers'
asks remain until their own payments arrive or the user removes them. The app does not invent a
refusal, and the earlier payment may still arrive.

Format 44 records the approved routing fee cap with each Lightning payment; a format 43 keyfile or backup is refused as older, like every earlier one.

Wallet keyfile and backup format 43 holds consensus version 23's state: the
account record's keys, ledger and coins fields (ledgers as `(root, n)` pairs,
the pending and finalisations frontiers, the received set's root and next
index), every sent coin with the fillers of its Send (a filler as its seed
alone, any other coin whole), the finalisations, the
ID's ledger, and a pending sigil as its prepare proof, sigil and receipt; it
keeps no publication or prepared range of a finalised batch. The completed
coins a mailbox refused for want of their note (`Wallet::kept_proofs`) are
sent coins.
Wallet keyfile and backup format 42 keeps the notes sent and received with
coins, a pending coin's with each of its candidates, the issued addresses
whose mailboxes take note-derived coins, with a pending coin paid to the
address its note derives the issued index of the mailbox that took it, the
completed proofs such a mailbox refused for want of their note
([notes](#notes-with-coins)), and the Lightning
payments made through the Lightning payout service. Wallet keyfile and backup format 41 adds the keyfile's instance
(`Wallet::instance`, `WalletService::instance`, wasm `instance()`): 16 random
bytes that name this copy of the wallet. Every save and reload of the keyfile
keeps them, so two tabs on one keyfile share them; a creation, every restore
(from the words or the backup) and every keyfile import (`import_keyfile`,
`checked_keyfile`, which re-encode the file, the one stored here included)
make fresh ones. A copy of the same seed put in place of another, which can
differ in addresses, contacts, requests and history, is told apart by it,
where the identity, which the seed derives, cannot tell them. The backup holds
no instance, and nothing signed or proved covers it. Format 40 records the courier each card given with a
payment names, and keeps one record of each request a contact sent, with where its
messages were found, in place of the bounded received history, the decline queue
and the separate tombstone list; a dropped settled record leaves a tombstone;
and it records with each payment the contact it went to (`Transfer::payee`).
Format 39 adds the share-card setting, the cards
given with payments, and a transfer's attached or received card. Format 38
adds the application data a front end keeps
with the wallet. Format 37 adds the outcomes of requests sent and listed and
the declines owed to contacts. Format 36 adds the record of a payment a `pay`
is making, kept until it has returned, and the intent each sent payment was
made under. Format 35 drops the finalised index from the
account state, its commitment and the account proof; the wallet reads the
finalised count off the last finalisation it keeps. Format 34 holds coins and
history that pay version-20 addresses, the blinded ID alone. Format 33 holds
version-19 ledger roots and signed requests that bind the deployment. Format
31 recorded the configured
uniqueness window in account proof and handoff statements, with version-17
ledger roots. Opening or restoring a wallet through `WalletService` checks the
proof window against the local network configuration. The wallet refuses
earlier keyfiles and backups. Format 30 stored the complete account-state
commitment and latest ledger root in the account validity proof. Format 29
introduced the compact publication proof and version-16 ledger roots.
Format 28 records pending and applied contact-card
rotations and the known courier routes for restored lookahead addresses.
Format 27 adds contacts, the public card and request tombstones, and the card that tells a payee who paid; format 26 keeps
with each sent payment the mailbox opening of the address it paid, which a post to its
courier carries; format 25 follows the mailbox-key preimage (old addresses no
longer open); format 24 adds the identity of the network the account
was made on, under consensus version 14's hashes: a wallet opened or restored
under another network's configuration is refused (`Error::OtherNetwork`). Format 23 added typed Lightning withdrawal openings and
pending payout state; format 22 keeps only the recording time of a paid
withdrawal, without the DA height and confirmations the bridge no longer
tells; format 21 added the withdrawal token an
unacknowledged claim goes to a gated bridge with; format 20 added withdrawal
openings and settlement
outcomes to format 19's prepared sigils, pending incoming candidates, independent
confirmation progress, completed-proof and successful-handoff delivery, and
per-publication retry metadata. Formats 18 and 19 introduced the independent
delivery flags. Keyfiles and encrypted backups use the same versioned account
record and require format 44.
Retry metadata and the refresh cursor change no account proof, signed pending
sigil, receipt or coin witness. The deterministic format-11 history fixture in
`crates/wallet/tests/fixtures` covers refusal of earlier history encodings.
