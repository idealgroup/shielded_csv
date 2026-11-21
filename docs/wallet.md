# Wallet state and payment lifecycle

Read for account keys, signing retries, recovery, backups, or wallet service
changes.
See [payment objects](protocol.md) for coin commitments.

`WalletService` (`crates/wallet/src/service.rs`) is the wallet SDK the CLI and
the browser wallet both run on. Its functions follow the spec's payment flow:
`create_outgoing_coin` (Send), `publish` (exclusion proof, then sign, prepare
and submit the sigil), `ratchet` (Ratchet), `deliver` (the coin — pending its
sigil, or its proof once ratcheted on — to a courier, a file or the platform's
download), `receive` (Receive, from a handoff or this wallet's courier;
`complete_incoming` finishes the pending coins whose sigil has landed) and
`update_ledger_state` (Update ledger state); `pay` runs the sender side for
many recipients on one sigil: it hands each its coin pending as soon as the
receipt is held, then waits for the account's own ratchet up to a caller-given
timeout with a caller-supplied `sleep`. Service endpoints are
deployment configuration: each frontend builds the `Network` from its own
flags or config, and the keyfile never stores them.

A `pay` that fails says whether it may be repeated. Its coins are saved before
`publish` runs. If `publish` fails before it signs anything (the vRPC or the
validator out of reach, the publisher on another consensus, the next key
already spent), nothing binds the account to those coins. A `pay` given time
to wait (a non-zero timeout, as the CLI's) unmakes them: the wallet is saved
as it was and the error is the cause's own, so paying again pays once. Left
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

Ordinary `pay`, including with a zero timeout, delivers earlier payments it
ratchets on to their couriers. The faucet instead uses `pay_deferred`, which
publishes without waiting or uploading any proofs, leaving delivery to its
background worker after releasing the wallet lock.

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
client advances its **ledger state** with an MMR consistency proof that the old root is
a prefix of the new one. Its **account anchor** stays at the last finalisation
(or the ID's bound root before its first ratchet). Each flow fetches its evidence:
`publish` needs a lifetime exclusion range; `ratchet` needs the pending sigil's
publication; `receive` needs the sender's coin proof and a history connection to
the receiver's ledger state. Services supply proofs within vRPC retention, with
archive fallback beyond it. See `crates/wallet/src/wallet.rs` and
`crates/wallet/src/service.rs` (`update_ledger_state`, `fetch_consistency`, `Wallet::update_ledger_state`).

Each wallet transition runs the spec relation that checks it
(`crates/core/src/relations/state_transition`): genesis at creation, the
outgoing-coin relation on a send, the incoming-coin relation on a receive,
update ledger state, and ratchet, plus the spec's PrepareSigil at
`finalise`. The wallet keeps the account validity proof the last relation
returned for the next one to verify; with the recursive proofs stubbed it only
carries the anchor, sent root and finalised index, and `Wallet::build` checks
they are the state's own. `mint` runs no relation and leaves the proof as it
is, since the balance is not one of its public inputs. The pending sigil is
kept **prepared** (`PreparedSigil`: the sigil, the exclusion root `ℓ_t` and
its ordinal, the sent root and count): `prepare_sigil` verified the account
proof, the sigil's key and commitment and the exclusion range when the sigil
was signed. It also checked a private MMR consistency proof from the state's
`ledger_state` to the exclusion endpoint, so value received on another
history cannot be hidden in the prepared state. `Wallet::finalise` requires
these roots to be equal and supplies an identity proof. The prepared
statement is unchanged; root authentication remains external and recursive
verification remains a stub. The ratchet relation and every pending coin's
proof need only the publication (`verify_sigil`). A payee never holds the
account proof.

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

An account's **identity** — its account id — is `H(0x01 ‖ accumulator ‖ P ‖
salt)`: the ledger accumulator the account is bound to, its genesis key `P`
(the first nullifier), and a secret salt. The wallet derives all three from a
seed bound to that accumulator (`ID`), fixed once at `Wallet::generate` and
never moved.
The preimages are domain-separated by a leading tag byte and all **protocol
format** (`crates/core/src/resource/id.rs`, documented side by side there):

| quantity | preimage | role |
|---|---|---|
| identity | `H(0x01 ‖ accumulator ‖ P ‖ salt)` | binds the root and the first nullifier; what addresses commit to |
| salt | `H(0x02 ‖ seed)` | hides the identity |
| address blind | `H(0x03 ‖ seed ‖ i_le)` | per-index, so blinds are re-derivable |
| address | `H(0x04 ‖ identity ‖ blind_i)` | a diversified address |
| key-schedule master | `H(0x05 ‖ seed ‖ accumulator)` | BIP32 master of every ephemeral key |
| sigil message | `H(0x06 ‖ cm(σ) ‖ anchor)` | what a sigil's signature is over |
| backup key | `H(0x08 ‖ seed)` | signs the account's backup; its public key names the backup at the courier |
| backup cipher key | `H(0x09 ‖ seed)` | encrypts the backup (XChaCha20-Poly1305) |
| backup message | `H(0x0a ‖ key ‖ previous ‖ H(backup))` | what a backup upload's signature is over ([Backup and restore](#backup-and-restore)) |
| contact key | `H(0x0b ‖ seed)` | signs the requests sent to contacts; its public key is on the contact card |
| request message | `H(0x0c ‖ request)` | what a sent request's signature is over ([payment requests](protocol.md#payment-requests)) |
| faucet token key | `H(0x11 ‖ seed)` | the secret the wallet's [faucet claim tokens](#faucet) derive from |
| escrow secret | `H(0x14 ‖ seed ‖ epoch_le ‖ handle)[..16]` | the gift secret of the escrow account the wallet opened `epoch`-th (counted across all handles) for a tip to an X handle ([names and tips](#names-and-tips)) |
| names message | `H(0x15 ‖ statement)` | what the name key signs a names-service call over ([names and tips](#names-and-tips)) |
| name key | `H(0x16 ‖ seed)` | the key a names service binds the wallet's X account to; signs its bundles and names calls ([names and tips](#names-and-tips)) |
| payout hint mask | `H(0x17 ‖ seed ‖ address)[..4]` | masks the index of one of the wallet's addresses that a names service keeps for it — a claim's address, and the highest address a bundle upload names — carried as `index_le ⊕ mask` ([names and tips](#names-and-tips)) |

The ephemeral key at rotation index `i` is the BIP32 child `i` of that master
(`IDSeed::ephemeral_privkey`); the genesis key `P` is child 0. The whole key
schedule — and with it both keys a state carries — reconstructs from
`(seed, accumulator, index)`, and one seed bound at two accumulators has two
disjoint schedules, genesis key included, so a wallet never reuses a
published key as a later account's genesis key. The tags matter: salt,
address blinds and key-schedule master all hash the seed, and nothing else
keeps them apart.

**The identity hashes the genesis key in**, and the genesis relation checks
`identity = H(0x01 ‖ anchor ‖ pubkey ‖ salt)` against the state with hashing
alone. That is what an identity needs: it fixes one first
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

`verify_sigil` refuses a publication more than `B` blocks after the end of
the exclusion range the sigil was prepared over, which is the sigil's anchor,
while consensus admits a sigil up to `A` blocks after its anchor. Recovery therefore depends on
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
Wallet construction from a keyfile also refuses a pending sigil prepared over
other sent coins than the state's, or whose exclusion root is not the ledger
state held.

A mint, a coin or a payment's coins whose save fails are undone in memory as
well (`WalletService::persist_or_restore`), so the wallet goes on from what a
reload would find and a retry makes the change once. A failed save does not
say what is in storage, so storage is read back first: the change is kept
when storage holds it or cannot be read.

`WalletService::publish` persists the signed sigil *before every submission attempt*,
including a retry after a failed save
(`crates/wallet/src/service.rs`). A failed submit leaves the account pending on that
sigil, and the next `publish` resends it unchanged; the publisher accepts the
same sigil again. Accepting answers with a **receipt**: the publisher's
signature over the sigil (`receipt_message`), promising it will be ingested,
or under validator sequencing the validator's. `publish` requires the pinned
key that signs receipts on the network's mode: the publisher key
(`Network::publisher_key`, `[publisher] pubkey`, `--publisher-key`) under L1
sequencing, the validator key (`Network::validator`) under validator
sequencing (`Network::consensus`, `sequencing`, `--sequencing`). It verifies the receipt against it and
the pending sigil, and keeps it with the pending sigil (`Pending::receipt`,
keyfile format 8). The payment is then **preconfirmed**: its admitting party promises inclusion,
but it is not yet in the ledger, and the account makes no other transition until it lands
and is ratcheted on. Frontends label a published payment preconfirmed only while
`WalletService::holds_receipt` is true. Under validator sequencing, `ratchet` advances each payment's independent
`Transfer::confirmation` to `L2Confirmed`, and persists it, as soon as the publication proof matches the
exact pending sigil and verifies under a validator-attested root, before it
fetches the consistency proof and runs the ratchet relation; their confirmation becomes
`Confirmed` when the ratchet completes. It also asks which DA transaction carried the sigil
(`/publication/{nullifier}`) and keeps it on each payment (`Transfer::txid`),
for the block-explorer link. Under validator sequencing the sigil's block
reaches the DA layer only after the ratchet, in a batch, so the lookup finds
nothing then, and a coin's proof usually arrives before its sender's block
is posted, so the lookup at receipt (by the coin's time, kept on the row as
`Transfer::anchor`) finds nothing either: each `update_ledger_state` asks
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
A link written, or a ledger-state change, uses the normal save and marks the
backup due. An update that only skips cooling-down keys does not save or bump
revision. The native service has a clock and the browser supplies one. Without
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
(`Wallet::pending_coin`: the prepared sigil, the coin's opening in the sent
coins it commits to, and the receipt): `pay` delivers each new payment's to
its destination right after `publish`, `WalletService::deliver_pending` the
rest with a courier — best effort and kept out of `publish`, so a slow
courier never holds up a payment; `pay` calls it, the CLI's `publish` after
publishing, and the web wallet from its background cycle, retrying a payment
whose courier refused. A payment handed over pending is `Delivered`, and
stays so through the ratchet. If the sender stays online, it also sends the
completed proof to the courier after ratcheting, so an offline recipient can
later receive the proof without completing it itself. `Transfer::proof_delivered`
tracks that delivery separately: a pending handoff does not set it. Failed
proof uploads remain eligible after reopening. `deliver_completed` performs
this best-effort pass; `pay`, the CLI ratchet command, and the browser cycle
arrange post-ratchet delivery. The ratchet itself performs no courier uploads,
so deferred faucet callers retain control of delivery timing. Manual file or
download handoffs can be repeated with `deliver` after ratcheting. Both handoffs
may coexist at the courier; identifier-based replay checks credit only once.
Sweep success follows the persisted completed-proof delivery state, so an earlier
failed pending upload cannot override a later successful proof upload.
`handoff_delivered` remembers the first successful handoff even if a later proof
upload fails; `PaymentDelivered` fires only on that first success.
Its independent `Transfer::confirmation` still progresses through `Published`,
`L2Confirmed` and `Confirmed`; handing over a coin does not confirm publication.
A failed pending delivery remains eligible for every `deliver_pending` call,
including after reopening, without waiting for the payer's ratchet.
Without a receipt (a sigil found already in the ledger) the coins wait for the
ratchet and go over as proofs. On the receiving side a courier pull, or a
handoff by hand, checks a pending coin — the prepared sigil verifies, the coin
opens under the sent coins it exposes, the coin is addressed here, and the
receipt verifies under the receipt key (`Network::receipt_key`: the pinned
`publisher_key` under L1 sequencing, the validator under validator
sequencing) — and authenticates the prepared endpoint under the pinned validator before
keeping it in the keyfile (`Wallet::receive_pending`, `WalletService::incoming`),
preconfirmed and not in the balance. An unknown endpoint is deferred without
being persisted or marked seen, so a lagging validator can catch up.
Pending candidates are identified by coin identifier and prepared statement,
not coin identifier alone: a replacement handoff may coexist with the dead
candidate for that coin. Expiry removes only the exact sigil's candidates;
a completion refusal removes only that coin's prepared candidate. Successful
credit still removes all candidates for that identifier and prevents replay.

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
marked seen, including landed overflow and whole coin proofs. They retry after
the ratchet; the signed pending state is never modified by the pull.
`glass wallet receive` reports that incoming credits are waiting for this
wallet's pending sigil and suggests `glass wallet ratchet`. Its deferred-entry
summary does not attribute all deferrals to proof services, and it does not
report an empty courier when entries were deferred. Incoming payment lines are
deduplicated by coin identifier, while the wallet retains every prepared
candidate for verification.

A pending receipt that fails the pinned key returns `PendingReceiptRejected`,
with a diagnostic naming `publisher_key` for L1 sequencing and `validator` for
validator sequencing. Courier pulls count this intrinsic refusal as rejected
and mark it seen, while node-supplied proof failures remain retryable.

These are local resource limits, not proof of a pending payment's validity. Authenticated but unavailable history still
leaves retained candidates pending; an archive is needed beyond retention.
`WalletService::complete_incoming`, run at the end of every courier pull and
every `update_ledger_state`, looks each pending sigil up; once it has landed
the wallet fetches the publication proof under a root the validator attests
and the consistency proof from the sigil's exclusion root to it, completes
each coin's proof (`PendingCoin::complete`, the spec's account coin case) and
credits it as a proof handed over whole — the payer need not have ratcheted,
nor be online. A pending coin is dropped as expired only when a verified
range from its exclusion root to a validator-attested root proves the key
absent throughout and at least `A` blocks have elapsed: the next block cannot
accept its anchor. The vRPC supplies that range, with the archive as fallback;
unavailable evidence leaves the coin pending. A missing inclusion response or
an unverified ordinal cannot establish expiry. The payer re-signs and hands
the coins over again. Invalid node-supplied consistency or receiver-history
proofs leave pending coins retryable, including after reload; only failures
intrinsic to the coin consume it.
With the demo publisher key, whose secret is public, anyone can sign a
receipt, so a pending coin is as good as the publisher behind it. A `409 in-ledger` means the key is spent: `publish` fetches
the publication proof, under a root the validator attests, and when it shows this very sigil (landed after an
attempt whose answer was lost) proceeds without a receipt; when it shows
another sigil under the key — another copy of the wallet, such as one restored
from an older backup, published first — the pending sigil can never land and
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
The publisher refuses a stale-anchored sigil at `submit`
(`SubmitError::StaleAnchor`, the same rule ingest applies, via
`Ledger::anchor_is_fresh`), and on that answer `publish` proves the sigil
dead, drops it, and signs afresh in the same command. A root the publisher's
ledger has never had is a different answer (`SubmitError::UnknownAnchor`,
HTTP 503): the publisher is most likely behind the vRPC that signed it, so the
sigil stays pending and `publish` says to resend later. While it is
pending, `WalletService::ratchet` reports how many blocks the sigil can still
land in before its anchor goes stale. No other path
re-signs a state, at any rotation index.

The keyfile (format-versioned; `Wallet::from_keyfile` refuses another
version) stores the seed, the BIP39 entropy it derives from, and the account
record: the committed `AccountState` whole, plus the wallet-only material
around it (rotation index, state blind, ID accumulator, issued-address
counter, the pending sigil as prepared, the last finalisation ratcheted on —
its prepared sigil, publication proof and consistency proof, from which
`coin_proof` proves any finalised coin — the pending incoming coins, the
account validity proof, the transfer history, the plaintext received and sent
coins behind the state's accumulator roots, and a revision counting the
saves). Keys, salt and address blinds re-derive from the
seed, bound accumulator, and counters; pending state and coin witnesses do
not, and must be preserved. On disk, `FileStorage` writes a temporary file,
syncs it, and renames it over the keyfile, so a crash cannot leave a truncated
keyfile without its pending sigil; it holds an exclusive lock on
`<keyfile>.lock` while open, so two processes cannot save over each other. The
keyfile is **not encrypted**: the seed and the BIP39 entropy are stored in the
clear, protected only by file permissions (the keyfile and its temporary file
are created mode 0600, in directories created 0700), and there is no integrity
check beyond the format version. Anyone who can read the file owns the account,
so back it up to media with the same protection. The browser wallet stores the
same bytes as hex in the page's `localStorage`, readable by any script on the
origin. (The courier backup, below, is encrypted, but holds no seed.) A browser wallet holds a Web Lock for each call into it, and a tab first
opens the wallet again from a keyfile another tab saved since (kept in IndexedDB
as well, which every tab reads alike), so tabs share one wallet and none saves
over another's state, as the lock file ensures for processes. A payment or gift
is also refused if the wallet found under the lock is not the one it was asked
of ([the web app](../web/README.md)). The 12 words alone restore the wallet only through its backup
([Backup and restore](#backup-and-restore)): they cannot re-derive the ID
accumulator the account binds. `Wallet::build` reconstructs identity and
keys, checks coin roots and the finalised watermark, and refuses a pending sigil
whose pubkey, commitment, anchor, exclusion root or sent coins differ from
the stored state, a finalisation whose publication root is not the state's
anchor, and a pending incoming coin that does not verify or is not addressed
here. This field check does not itself verify the pending signature. `ratchet` later matches the
accepted publication against the pending sigil. Storing the
struct rather than the handful of
non-derivable fields keeps one field list instead of two as the state grows its
finalisation half.

**The `accumulator` in those preimages is `StateRoot::digest()`** — the history
MMR root itself (the genesis root when no later root is supplied). The bound
value has to keep its meaning forever, and that root can: it is append-only, so
"the bound root is an ancestor of the current one" stays provable by an MMR
consistency proof against any later root (the spec's *Update Global
Accumulator* check), it is the ledger's own content commitment rather than a
derived index, and **every node shape serves it** — `Pruned` and `Archival`
maintain the same history MMR and produce identical `StateRoot`s over the same
history, which the validator attests. The bound root is also the account's anchor until its first ratchet:
`genesis` checks the identity binds the anchor, only a ratchet moves the
anchor, and `Wallet::build` refuses a keyfile where an unratcheted account's
anchor and ID accumulator disagree — so one identity cannot stand up two
accounts anchored at different roots, each proving exclusion only from its
own.

Binding the accumulator is also what makes an identity **unique per point in the
chain** — the spec's requirement that an identity be unique with regard to a
block height/hash. The accumulator sits inside the account-id preimage, so one
seed at a different accumulator is a *different* identity, with a different
genesis key and first nullifier, rather than a second instantiation of one.
Reusing the same pair reproduces the same genesis nullifier, so duplicates
collapse at finalization and only one can ever spend.

**Addresses commit to the ID, not to a key** — the spec's "commitment to an
account ID, blinded for recipient privacy". Varying `i` gives **diversified
addresses**: many valid at once, mutually unlinkable, so a payer holding one cannot
link it to payments made to another. Blinds derive from the seed, so the keyfile
persists only an issued counter (`addresses_issued`) and a seed-plus-counter
recovery with the same ID accumulator restores every address.
`AccountState.identity` pins the one identity;
`Wallet::new_address` issues; `wallet address --new` on the CLI.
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
every issued address, since a request carries no expiry and a payment may
arrive on an old one. An entry that fails for a reason of its own (a coin
that overflows the balance, an invalid sender coin proof, or junk) is counted
rejected and skipped, so one bad entry never blocks the entries after it.
These entry-specific failures are classified explicitly. A failure of the
wallet's own services, storage or configuration ends the pull without consuming
the entry. This includes invalid history consistency proofs from a vRPC or
archive: neither a failed sender-anchor check nor a failed receiver-history
advance makes a valid payment invalid. Corrected proofs can credit it on the
next pull in the same session. A payment to a bare address, or a request without a
courier, goes to a file (`Destination::File`) or the platform's download
(`Destination::FileDownload`; in the web app the payer shares it from the
payment's history row). A payer may also choose a file over the request's
courier: the payment's `courier` (where it delivers on its own) is then
empty, and `request_courier` keeps the request's for a later `deliver` that
names no destination.

**The accumulator is a creation lower bound, not a freshness requirement**, so
`generate` never needs connectivity. `Wallet::generate_at` binds the best root the
device knows; `Wallet::generate` falls back to the genesis root
(`StateRoot::genesis()`), a protocol constant. Either way the account's
`ledger_state` starts at the bound root — the spec's Genesis constraint (set
`ledgerState` to the bound accumulator) — and every later root must prove
itself an append-only successor by consistency proof; no wallet ever takes a
first root on trust. A stale root is sound — it only lengthens the genesis
lifetime-uniqueness range, and the genesis root gives the full-history range.
Consequently `next_nullifier()` is **stable from birth**: later anchoring
never moves it, so an address handed out at creation stays valid.

Keys follow the demo's BIP32 rotation (child `index`) — the spec's
freshly-random per-finalisation key is a separate, unaddressed divergence. As with
everything PCD-shaped here, nothing *enforces* these derivations (`Sigil::verify`
only checks a signature by whatever key signed); this makes the data flow carry the
right witnesses for a real circuit.

## Gifts

A gift hands a coin to someone who has no wallet yet, or has one but no
address to give. It is an ordinary payment to a throwaway account, and a link
that carries the account's secret.

- `Gift::generate` makes a 16-byte secret (32 hex digits). The account is the
  one its 12 BIP39 words derive (`Wallet::from_mnemonic`), bound to the
  genesis root so that the secret alone derives it again. Its first
  address is the gift's address; the account's first spend therefore proves its
  key unspent over the whole history, a longer range than a wallet bound at a
  recent root needs.
- `WalletService::give(gift, courier, amount, ..)` pays that address with `pay`:
  the coin goes to the courier, as it does for any payee (pending, right
  after the publisher's receipt, or as its proof), where the gift account
  pulls its address's mailbox. `gift_status` reports a pending coin `Ready`
  only once its sigil is in the ledger, since a sweep cannot credit it before,
  and `sweep` reports `delivered` only once its own sigil landed, though it
  hands its coin over pending right after publishing. The caller makes and keeps the gift
  first, since a payment made but not confirmed published still belongs to that
  account. The browser saves the secret synchronously before paying and refuses
  to pay if that save fails. Once saved, the secret stays in Activity even if
  paying fails: a signed or submitted payment may exist despite an error, and
  a failed wallet-state read cannot prove otherwise. This can leave an
  unfunded gift entry, which the giver can remove explicitly. Each giver gift
  is stored separately (`glass_given_gift:<id>`, with a random record id);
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
  into it as one more received coin, and one with no wallet makes one first. The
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
  one claim cannot erase another; a reload resumes every pending claim. Older
  single-gift recovery entries remain readable until that gift finishes.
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
- `WalletService::gift_status(network, transport, gift)` says where a gift
  stands from the ledger and the courier alone, making no account and storing
  nothing: `Claimed` (the first nullifier is in the ledger, attested as
  above), else `Ready { amount }` (a coin proof for the gift's address waits in
  the courier's mailbox; the amount is what that proof states, verified only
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
  then cannot be swept at all, and the coin is gone. Until then only whoever
  holds the link, the giver included, can take it back, by sweeping it into
  their own wallet: a giver who loses the link loses the coin.

**Treat a gift like cash.** The giver keeps the secret until the recipient
sweeps, so the giver can spend the coin again in that window, and the recipient
can lose the race; and anyone who reads the link (a messenger's server, a
shared screen) can sweep first, since the secret is the only thing that
authorises the account. The first sweep to land wins, and nothing in the
protocol shows who held the secret. The courier sees the gift account's
address and its proof in plaintext, like any payee's. Send only small amounts
this way, and by a channel you trust.

## Requests from contacts

A contact is a name and a payment request of theirs for any amount, which
names an address and its courier: enough both to pay them and to ask them to
pay. `WalletService::send_request` posts a request to the courier a
contact's request names, in the mailbox of its address, as its bech32m text,
signed by the wallet's contact key, whose public key
`WalletService::contact_card` puts on the request it hands out as its
contact card ([signed requests](protocol.md#payment-requests)). The payer's pull
lists every issued address, the contact card's included, and keeps each
request for this wallet's network it finds there
(`WalletService::requests`, the newest 50 kept for the session, listed
once however often or wherever it was posted); `WalletService::has_paid` says
whether this wallet has paid a request's address, which is the request's own.

A request is named only by the address it pays: the web app shows a
contact's name only when that address is the one saved for the contact, so
paying a request named after a contact pays that contact's saved address, and
a request can never borrow a contact's name for another address. A name is the
user's own note on an address and decides nothing else; the signature
(`PaymentRequest::signer`) is not used to name a request. A request a
contact sends on a fresh address is therefore listed by that address, like
any other. Nothing else is checked: anyone who has one of the wallet's
addresses can post a request, and the courier holds every request in
plaintext, so it sees who asks whom for what (the one contact key links every
request a wallet sends) and can withhold or alter a request.
A signed request can be posted again by anyone who has it, which only asks
again for a payment to its signer. Spam and unencrypted requests are accepted
for now; a request is only ever paid by the user. Listing a request changes
no account state, so new requests are listed while a finalisation awaits its
ratchet, while the same pull defers its credits.


## Names and tips

A wallet can tip an X account by its handle (`WalletService::tip`, `glass
wallet tip @handle <amount>`), through a **names service** (`[names]`, served
by `glass faucet` under `/names`; [API](../API.md#names)), found at
`Network::names` (`[wallet] names`, `--names`, the browser config's `names`).

The browser also sends a confirmed list of up to 25 handles through
`WalletService::tip_many`. It checks every confirmed route against the names
service, verifies the total against the balance, and reserves distinct escrow
epochs within the wallet's available record slots. It then uses the ordinary
multi-recipient payment flow. Each transfer's handle, the batch's random
token and any escrow records are saved with the coins before publication.
Each payment records the token with a digest of the list as confirmed
(every row's handle, route and the address a direct tip pays, the amount,
in order: `TipBatch`), and repeating a saved batch returns the original
payment IDs only for that very list; a changed list under the same token
is refused (`BadTipBatch`) before any ID is returned. The wallet's
publication and delivery cycle finishes those transfers independently of
the browser's saved review. A changed or refused route leaves the batch
unpaid. The batch token is local wallet history metadata and does not enter
a coin, sigil or signed request.

The service has two roles.

**Registrar.** A wallet registers in two steps, so that nothing in a link
chooses the key. The X sign-in (`WalletService::name_login_url`, `GET
/names/login/x`) names no key: it verifies the account and comes back to the
service's app with a one-time code for it, and its handle, in the address's
fragment (`#names=signed_in&code=…&handle=…`), which the browser never sends
to the app's server. The wallet then
sends that code in a call signed by its **name key**
(`WalletService::register_name`, `glass wallet name register --code`), which
binds the account — its numeric X id and current handle — to the key that
signed. The name key is a derivation of its own, `H(0x16 ‖ seed)`
(`Wallet::name_key`), not the contact key, so the key a lookup returns names
the wallet to no one holding one of its contact cards. It signs bundles in the
existing signed-request format, which any key can sign
([signed requests](protocol.md#payment-requests)): nothing in the format is
tied to the contact key but which key signs, and a payer checks a bundle
against the name key its lookup returned. An account already bound to another
key is refused (`409 bound`) unless the call asks to replace it, which drops
the old key's bundles; a registration under a new handle moves the name, the
registrar pinning the X id. A sign-in is X's word on who holds a handle at
that moment, so a newer one supersedes the older codes it contradicts:
every code still outstanding for the same account or for the same handle is
dropped when a sign-in makes a new one. An older code therefore never moves
a renamed account back to its old handle, nor takes that handle from the
account that registered it since. A sign-in also suspends, before its code is
handed out, every binding it shows stale: another account registered under
its handle (X gave the handle away) and its own account's registration
under another handle (it renamed). Their handle is cleared and the registry
written first, so from then on, through a restart too, lookups and key
queries answer those handles unregistered: a tip goes to escrow, and a
sender's kept bundle is reported changed (`NameKeyChanged`) rather than
paid. The suspended account keeps everything held by account or key (its
bundles, its upload hint, its claimed payouts), and is active again under
whichever handle its next registration names; the new binding is made only
when the sign-in's code is registered, and a code that expires unredeemed
leaves the handle unregistered. A sign-in whose suspension cannot be saved
fails. The registration also keeps the
account's display name as X's API gave it at that sign-in, bound to the
X id: lookups and key queries return it (`name`) as the name of the account
a handle's bundles pay. Every display name a remote party gives — X's API
here, a profile page's preview, a names service's answer to a wallet — goes
through one cleanup (`glass_wallet::names::display_name`, and the web app's
`displayName`): control characters and the invisible and
direction-changing ones (zero-width spaces and marks, bidi embeddings,
overrides and isolates, the byte-order mark) are dropped, at most 64
characters kept, so a name cannot reorder or hide what is shown beside it.
An account a service answers a wallet with (`register_name`,
`name_account`, a top-up) is refused unless it names a handle, read as any
handle is, and an X id of digits. The code is a bearer secret for ten minutes:
whoever registers it first binds the account, and it reaches only the browser
that signed in, at the app's address. The wallet then uploads a
batch of **bundles** (`WalletService::top_up_bundles`, `glass wallet name
register`, which follows the registration, or `name top-up`): payment requests on fresh diversified addresses, naming its
courier and no amount, signed by the name key, and one reusable
**last-resort** request. The service checks every signature against the bound
key. The registry is written whole on every change, and a change is made to
a copy and served only once it is written: one the service cannot save is
refused (`503 storage`), seen by no later call, and never made permanent by
a later save. A write can fail after its file has replaced the registry's
(its directory then cannot be synced); the service then writes the registry
as served back over it and reads the file back, and what the file holds is
what it serves and answers: the change refused while the file holds the
registry as it was, made (and answered so) only if writing it back failed
and the file still holds the change. So the answer, what later calls see and
what a restart reads agree (unless the file cannot even be read back, when
the change is refused and a restart reads whatever the storage kept). Calls that change nothing (a lookup of a handle
no wallet registered or answered with the last resort, a refused upload, a
poll with nothing to drop) never copy the registry. A request's signature
says who signed it, not what it is for, so the
upload is itself a call signed by the name key (`bundles`, below) naming each
bundle's role, and the service takes an address in one role only, once,
across every name it holds: a pairwise bundle once handed out is never taken
back as the last resort (which every later sender would be given), nor a
last resort, current or replaced, as a pairwise bundle, and an address one
name holds, in either role, is refused to every other (one wallet's name key
may be bound under several accounts, and two copies of it could otherwise
upload one address under two handles, each handing it out as pairwise). For
this the service records every address it hands
out as a pairwise bundle, and every last resort it replaces, for good:
`used.bin` beside the registry, 32 bytes an address, appended and synced
before the registry change that hands it out is written, so it names every
address any answer has named (a crash between the two, or a registry
write refused for storage, leaves an address recorded that was not yet
handed out, which only stops it being uploaded again, or handed out: a
lookup passes over, and drops, a bundle `used.bin` names, a last resort it
names is not answered, `/names/account` counts neither, so the wallet
uploads in their place, and an upload drops such bundles). Every registry written
names how many records `used.bin` held then and their SHA-256 (`used`),
appended under the same lock as every record, so the log on disk always
starts with the records its registry names and may hold more (those of a
write that never came); at start-up a `used.bin` that holds fewer, or
others, is refused. An append cut short (a short write, a failed sync) is cut back to
the last whole record, then and again before the next append if that
failed too, and a torn tail is cut when the file is opened: every record
starts on its 32-byte boundary, so none recorded whole is ever read back
split. It is kept apart from the registry, which is rewritten whole, and
grows only with what wallets upload: each address in it was uploaded by a
bound name key in a signed call, and a lookup, unauthenticated, can only use
up what a wallet uploaded (at most `max_bundles` held per name at once, a
top-up adding at most 50), never add to it. A wallet uploads at most `names::MAX_TOP_UP` (50)
pairwise bundles in one top-up, whatever `max_bundles` the service names, so
a service's answer never makes it allocate and sign more in one call; the
rest follow on later top-ups.

Each upload also names the highest address it issued for it (the new last
resort's if it has one, else its last pairwise bundle's) by that address's
hint, `Wallet::payout_hint` (`issued` in the signed `bundles` call; an
upload adding an address must name one); the service keeps it, with the
address, for the key that signed — by name key, not under the handle or
the account — and returns both in `/names/account` (`issued`, the bound
key's) and `POST /names/issued` (the signing key's own), with the couriers
the key's uploads named (`couriers`: for each, newest first, at most
`names::ISSUED_COURIERS` (4), the last bundle uploaded naming it, a request
the key signed; the service sees each bundle's courier anyway, in every
lookup that hands it out). `top_up_bundles`
first takes that up: when the hint unmasks to an index of this wallet's at
that address (`Wallet::hinted_index`) beyond the addresses it has issued, it
counts every address up to it issued and saves that, whether or not it then
uploads. A wallet restored from a keyfile saved before an upload so watches
every address the service may still hand a sender (its courier sync pulls
each issued address), and its next upload names only addresses past them,
never one a sender was given before. The service cannot read the hint, so
it cannot tell which of two hints is higher; instead each upload names the
hint it read (`previous`, signed), and the service takes it only while that
is still the key's hint (`409 issued` otherwise). An upload issues past the
hint it read, so the hint only ever moves to a higher address, whatever
order two copies' uploads arrive in: the copy whose upload came second
reads the account again, takes the new hint up, and uploads on fresh
addresses (`top_up_bundles`, up to three uploads a call).

**Recovering the uploaded range.** A wallet that ever uploaded addresses
under its name key learns the highest of them again, eventually, whatever
became of the handle, the binding, the network or its own storage in
between:

- The hint is kept by name key. A rekey (`replace`), the handle passing to
  another X account, the account renaming, and the key being bound under
  several accounts in turn leave it where it was. One wallet has one name
  key and one address counter, so its uploads under any account draw on the
  same addresses, and one hint per key, compared and set across all of them,
  is the wallet's highest. `POST /names/issued` is signed as no handle
  (`-`) and answers the signing key's own hint, or none: a restored wallet
  need not know which handle it uploaded under.
- `WalletService::recover_issued` reads it and takes it up, and returns
  the couriers it names (`Recovered::couriers`), each read from a bundle
  this wallet's own name key signed for this network (anything else is
  passed over): tips to the addresses taken up were delivered there, which
  need not be the courier the restored wallet's configuration names. `glass
  wallet restore` runs it once, pulls from each of those couriers once, the
  one it names now included (the addresses just taken up were never pulled
  from, wherever they point), then collects by key (`collect_owed`, below),
  warning if it cannot, and prints the balance after; `glass wallet name
  recover` runs all three on demand. The web app keeps them with the
  restored wallet alone, in its browser metadata (`glass_x_couriers`),
  apart from the couriers chosen in the browser: every sync of that wallet
  pulls from both, and no other wallet opened in the browser pulls from or
  lists them, which would show those couriers its own addresses. The
  couriers found are added to those saved, read first in the same
  transaction: a recovery whose couriers cannot be saved there, or whose
  saved couriers cannot be read (never taken for none, which the write
  would replace), is not counted done and runs again (they are pulled from
  for that wallet's session meanwhile). The web app runs them only for a wallet
  restored in the browser (from its words or its file) whose user said
  which X handle it linked: the linked handle is browser-only metadata,
  which a restore in another browser does not bring, so where the network
  has a names service the restore asks once, "If you linked an X handle to
  this wallet, enter it so tips sent to it are found again.", with Find my
  tips and I didn't link one. The question is saved in the restored
  wallet's browser metadata (`glass_x_restore`) and asked again after a
  reload until answered. It names the restore that asked it (the install
  marker every install writes afresh), and so does its answer: an answer
  settles only its own restore's question, never a later restore's of the
  same wallet, and stands only while that restore's install marker is the
  one installed: a tab that does not hold the later restore's question
  (one that could not be saved is held only where the restore ran) does
  not act on the earlier answer either. A question the restore cannot save is held by
  the page for that wallet's session, shown with "This browser could not
  save this question, so it is not asked again after you leave. Free some
  browser storage.", and written by each refresh as soon as storage takes
  it. An answer that cannot be saved leaves the question open and says "This
  browser could not save your answer. Free some browser storage, then try
  again.", with Not now, which puts the question off until the page is
  loaded again. A handle entered (typed as on Tip on X: the field shows
  what was typed or pasted, and it is read once, one leading `@` and the
  space around it allowed and anything else — a second `@`, a space
  inside, one too long — refused, never read as a shorter or other
  handle) is saved as owed recovery. Every tip check (every 20 s at most)
  goes by the question the page shows, decided in one place from the
  question saved and the one held unsaved (`restoreFor` in main.jsx): an
  earlier restore's owed recovery waits while a later restore's question
  is open, saved or held. Owed, across reloads, it runs `recover_issued`
  and then `collect_owed`
  until both succeed, then asks the service whether the key holds that
  handle (`/names/account`, signed by the key): held, and no handle linked
  in the browser by the time the answer is saved, it is linked, collected
  for and topped up as a claim's link is (a handle linked meanwhile, the
  user's later choice, stays linked, and the typed one is collected on as
  owed); not held (`403 key`,
  `404 not_registered`), it is collected on only until the service says
  the key is owed nothing there, and the user is told once that it is not
  linked and can sign in with X to link it. Every handle `collect_owed`
  found a payout not settled under (still arriving, or credited without the
  service confirming its acknowledgement) is collected on the same way, so a
  browser that never knew the handles the wallet claimed under brings
  those payouts in too. The typed handle decides only which handle is
  asked about. A wallet created in the browser, or one whose user answered
  I didn't link one, never runs either on its own: a claim needs a linked
  handle, which that user says there never was, and a wallet that never
  used the names service does not show it its name key unasked.
  `top_up_bundles` takes the bound key's hint up from `/names/account`
  before every upload, and whichever of its calls is refused for the key
  (`403 key`, `404 not_registered`) — the first account read, the upload,
  or the account read again after `409 issued` — runs `recover_issued`
  first, returning the refusal only once that succeeded and its failure
  otherwise: a frontend that lets a handle go on that refusal (the web app
  unlinks it) does so only once the hint is taken up, never on a
  timeout.
- A hint taken up counts only once it is saved: a save that fails undoes the
  count in memory too, so the next attempt takes it up again rather than
  find it taken. Where the failed save cannot be shown to have left storage
  without it (storage cannot be read back), the count is kept in memory
  and the wallet marked unsaved, and every names and tips call
  (`resolve_handle`, `forget_handle`, `tip`, `take_back`, `refresh_tips`,
  `top_up_bundles`, `recover_issued`, `collect_payouts`, `collect_owed`,
  `claim_tips`) saves an unsaved wallet first (`save_unsaved`), failing if
  it cannot: no retry reports success over a change storage may not hold.
  The same holds for a payout's claim hint, for the addresses a top-up or
  a claim issues before it names them, for a bundle `resolve_handle`
  keeps (kept unsaved, it is saved by the next call, which then reuses it
  rather than take another from the service), and for what a take-back's
  escrow account saves into the sender's wallet. A top-up signs and
  encodes its batch, and a claim its request, on the addresses next in
  turn before issuing them, so one that can never be made (a courier too
  long for a request, say) issues and saves no address.
- Work saved before a step the service can refuse is reused, not made
  again. A top-up keeps its batch pending in the keyfile (the addresses,
  and the hint it was built against) until an upload naming it is taken:
  refused (`503 storage`, say), or its answer lost, the next top-up, after
  a restart too, uploads the same addresses again before it issues more,
  as far as the key's hint shows none was taken since: all of them while
  the hint is the one the batch was built against, those past it once it
  has moved to one of this wallet's addresses (no upload names anything
  past its own hint, and the hint only moves up), and none once it has
  moved to one the wallet cannot read. Those passed over stay issued and
  watched, and are never uploaded again. So refusals, however many, cost
  one batch of addresses (at most 51), not one a retry. An upload refused
  `409 used` (an address in it was handed out or replaced already, say by
  a registry restored from before the upload beside a newer `used.bin`)
  can never be taken: the batch is retired — its addresses stay issued and
  watched, never uploaded again — and the next attempt, in the same call,
  uploads fresh ones. A claim the service refused outright leaves its
  address to the call's next claim, so a call's outright refusals cost one
  address; a claim whose outcome is unknown keeps its address to itself
  (below). A take-back keeps the refund address it issued in its record
  (`Escrow::refund`), so an attempt that stops before signing leaves it to
  the next rather than issue another.
- At most `KEYS_KEPT` (8) hints are kept per X account, each counted against
  the account its key's last upload was made under, the one uploaded there
  longest ago going first. Only whoever signs in as that account can make
  eight other keys upload under it; an account that later holds the handle
  counts its own. The registry so holds at most eight hints for each account
  it has bound.

**What an answer leaves reusable.** For each names call the wallet keeps
something for, its answer is taken as accepted, refused, or unknown, and
only an outright refusal — one the service gives before it keeps anything
of the call — lets the wallet use what the call named for anything else.
An answer that says an address is spent retires it: never named again,
still issued and watched. On anything else the same request is made again,
or what it named is retired.

| Call (what is kept) | 2xx | Refused outright | Address spent | 5xx, other words, timeout, transport error, answer lost |
|---|---|---|---|---|
| Bundle upload (`PendingUpload`) | Taken: those addresses leave the batch for good | `409 issued`, `400 hint`/`bundle`/`duplicate`/`too_many`/`handle`/`body`, `401 signature`, `403 key`, `404 not_registered`, `503 storage`: the same addresses uploaded again, in the same role (after `409 issued` only those past the key's new hint) | `409 used`: the whole batch retired; fresh addresses on the next attempt | Unknown: the batch is kept and uploaded again; an upload that was taken moved the key's hint, so the next one is `409 issued` and reuses only addresses past the hint |
| Claim (its address, within one `claim_tips`) | Accepted: the address is that claim's alone | `400 hint`/`request`/`handle`/`body`, `401 signature`, `403 key`, `404 not_registered`/`escrow`, `409 claimed`, `410 expired`/`taken_back`: the address goes to the call's next claim | — | Unknown (`502 failed` and `503 storage` may come after the claim was recorded; the claim's timeout is a `503` with no body): the address is retired and the next claim takes a fresh one; a sweep to it is found from the listing |
| Escrow hand-over (`Escrow::proof`, `uploaded`) | `uploaded` set | Every refusal leaves the record as it was, and the next refresh hands the same account over | — | The same: an upload made again is answered as the same escrow (`new: false`) |
| `received` (nothing) | Settled | Not settled: acknowledged again by the next collection | — | The same |

A take-back's refund address (`Escrow::refund`) is not a names call's: it
is reused only by a take-back of the same escrow, and once that sweep is
signed it is resumed, never signed again. Each bucket is bounded: a
pending batch holds at most 51 addresses (`MAX_TOP_UP` + 1); a top-up
retires at most one batch an attempt, `UPLOAD_ATTEMPTS` (3) a call; a
claim costs at most one address, `MAX_CLAIMS` (100) a call, and outright
refusals one address a call in all. The same claim made again is answered
again by the service, so a claim could be retried rather than its address
retired; the wallet retires it, since the listing finds the payout either
way.

What this does not cover: a hint pushed out by eight newer keys' uploads
under the same account is gone, and a wallet restored from before its own
uploads then watches only the addresses its keyfile counts; the service is
trusted to keep and answer the hint, and one that withholds it or loses its
data directory hides the range the same way; a CLI keyfile copied back from
an older save takes it up only when `name recover` (or `name top-up` for a
handle bound to it) is run; a wallet restored in the browser whose user
answered I didn't link one (or put it off and never answered) does not
take it up until a handle is linked again, which recovers through
`top_up_bundles` (the claim tops up right after linking, and the tip check
every 5 minutes while linked); a question the restore could not save and
storage never took while the page was open is gone once it is closed;
couriers of uploads pushed out of the hint (more than four) are not named;
and entering a handle shows the service the
wallet's name key, with the browser's address, on each recovery attempt
until one succeeds, and then that key together with the handle entered.

A lookup (`WalletService::lookup_handle`, unauthenticated) returns the X
id, the name key and one bundle, recorded used and written out before it is
answered. What is enforced: a **pairwise** bundle's address is handed to one
lookup only, ever, and is never taken again in either role, for as long as
the service's data directory lives. With no pairwise bundle left a lookup
returns the wallet's **last-resort** request and says so (`last_resort`):
that one address is shared by every lookup made while it is the one held,
which may be many senders, and the sender is told. Once replaced it is
never taken again, in either role. A sender that keeps a bundle (below) pays
it again on every later tip: pairwise means one bundle per sender, not one
payment per address.

A sender **keeps the bundle it was given**: the design is pairwise, so the
first lookup's bundle is that sender's standing address for the handle.
`WalletService::resolve_handle` (what a frontend shows before paying, and
what `tip` runs; `Resolved::Registered` carries the account's display name
from the service's answer) looks a handle up only when this wallet keeps no bundle for
it, checks the answer (signed by the name key the service named, naming a
courier and no amount, the account's X id digits) and keeps it in the keyfile and backup (`TipPayee`:
handle, X id, name key, request, and whether it was the last-resort one),
at most 500, the one kept longest ago dropped first. The kept bundles are
a plain local cache: they have no part in which of two copies' backups is
the later (`Wallet::precedes`), so a copy that never saw a bundle, or
forgot it, replaces a backup that kept it, and a wallet restored from that
backup takes the handle's current key as a first lookup does, without the
warning below (a known limit, [status](status.md)). Every later resolve and
tip pays the kept bundle, asking the service only who the handle names now
(`POST /names/key`, which hands out no bundle). If that is another key or
account, or no one, the kept bundle is not replaced: the call fails with
`Error::NameKeyChanged` ("this handle's key changed"), and only
`WalletService::forget_handle` (`glass wallet tip-forget`), the user's
decision, lets the next resolve look the handle up afresh. A kept
last-resort bundle is reused as any other. `tip` pays a registered handle's
kept bundle as an ordinary `pay`. Either way, the payment a tip makes records
the handle it tipped in its history row (`Transfer::tip`, with the coin,
before the payment is saved), so a frontend labels it a tip from the payment
alone: forgetting the kept bundle, a later change of the handle's key, or a
dropped escrow record leaves the label as it was, and the keyfile and backup
restore it. The wallet keeps its bundles topped up by
calling `top_up_bundles` when it syncs; it signs the batch first, then
issues (and saves) the addresses with the batch kept pending, then
uploads, reusing a batch no upload was taken for before it issues more
(above).

Calls a wallet makes as its name (`account`, `bundles`, `tips`, `claim`,
`received`) carry a BIP340
signature by the name key over `H(0x15 ‖ statement)`, the statement naming
the call, the handle, the time and the call's arguments
(`glass_wallet::names::statement`); the service takes it within 300 s of its
clock. The tag keeps it apart from a request signature.

**Escrow.** A handle with no registered wallet is tipped into an **escrow
account**: a gift account ([Gifts](#gifts)) whose secret the sender derives
from its own seed, the handle and an epoch (`Wallet::escrow_secret`, the
table above), so the sender can always re-derive it. **Every tip into escrow
opens an account of its own**, at the wallet's next epoch
(`Wallet::next_escrow_epoch`: a count of the escrow accounts it has opened,
for any handle, kept in the keyfile apart from the records, so it never goes
back when records go): no account is ever
paid twice, so an account's one coin is all any sweep of it moves, and an
account's key, spent once by whichever sweep lands, never has to cover a
coin that came after. `tip` pays the new account's address with a request
naming the service's courier (`GET /names/status`), saving the escrow record
(`Escrow` in the keyfile: handle, epoch, address, courier, tip time, expiry,
whether the service holds it, state, the tip's coin proof) with the
payment's coin, in the save that makes the payment — so a paid escrow's
record is never lost, and a tip refused before it is paid (an insufficient
balance, say) leaves none behind.

**Hand-over.** The service takes an escrow account only funded, from the
sender's proof. The ratchet that finalises the tip keeps its coin proof in
the record (only the last finalisation proves a coin, and the courier keeps
a coin for its TTL only), and the wallet then hands the service the secret
with that proof (`POST /names/escrow`; `tip` itself when the payment is
final within its timeout, else `refresh_tips`, which a frontend runs as it
syncs). The service credits the proof to its own copy of the account,
verifying it as the account verifies any coin proof, and answers success
only once the account holds the coin: an upload it cannot credit yet (its
proof services lag behind the tip, or are out of reach) is refused as
retryable and leaves nothing claimable behind. Only that success marks the
record handed over (`Escrow::uploaded`); a refusal, a lost answer or an
upload never made leaves it as it was, its proof kept, and the next refresh
hands it over again (an upload made again after a lost answer is answered
as the same escrow). A proof is dropped only once its account is closed. No
courier is involved: the payment's coin reaches the service's courier as
any payment's does, but the service never pulls it. Until the service holds
it a tip is **landing** (`TipStatus::Landing`): only its sender can move it.
The service's answer names the expiry it honours claims to, `escrow_days`
from when it took the account, which it keeps with the account: a later
change of `escrow_days` moves no deadline already quoted, and an upload made
again is answered with the same one. The record keeps the earlier of that
and its own (`escrow_days` from the tip), so the wallet never waits on a
deadline the service has passed. A tip still not handed over at its own expiry is
refunded as any expired one.

`tip` takes the route a frontend showed the user, if it showed one
(`ConfirmedRoute`: escrow, or the address of the handle's kept bundle). A
handle resolved anywhere else by the time the tip is paid — one that linked a
wallet in between, so the tip would no longer be escrowed and revocable —
pays nothing and fails with `Error::TipRouteChanged`, for the frontend to
resolve and ask again. `glass wallet tip` shows nothing first and passes
none; it prints where the tip went.

**Claims and payouts.** The service keeps each account's keyfile under
`[names] data_dir` (`FileStorage`, one per account), bound at the genesis
root as a gift's is, its sweep its first and only spend. The handle's
wallet, signed in as above, lists the tips held for it
(`WalletService::waiting_tips`: amount, time, expiry and state per account,
one per tip) and claims every waiting one in one `WalletService::claim_tips`
(`glass wallet name claim`): one payment request per account, on a fresh
address of the wallet's saved before the claim is sent (or the address of
a claim the same call made that the service refused outright: a claim
whose outcome is unknown may yet be swept to its address, which no other
claim then names), naming the
service's own courier, as the faucet requires of the requests it pays (the
service delivers the sweep's coin there too, and retries from its poll, so
no other host is contacted on a claimant's word). The claim also carries the
address's **hint**, its index masked (`Wallet::payout_hint`: `index_le ⊕
H(0x17 ‖ seed ‖ address)[..4]`, the table above), which the service keeps
with the claim and lists back with its payout without learning the index. The service records the
claim — the address and the name key that signed it — before it signs the
sweep, sweeps the account's coin to it (`WalletService::sweep_credited`,
which pulls no courier), and answers with the sweep's handoff once the
publisher's receipt is held. An account is swept once: the same claim made
again is answered again, any other is `409 claimed`.

The payout is served by the service, not only through the courier: every
listing (`POST /names/tips`) names, to the key that claimed it, each claimed
account's payout — the address it pays, its coin, its handoff (the coin
pending its sigil while the receipt is held and its whole proof once the
service's copy has ratcheted on it, which the service's poll does every
15 s) and the claim's hint — until that key says it is credited (`POST
/names/received`, signed). The listing is served in **pages**: at most
`names::TIPS_PAGE` (100) tips, in the order of their escrow addresses, ending
before a tip that would take the page past `names::TIPS_PAGE_BYTES` (1 MiB;
a tip that alone would is listed without its handoff), each page its own
call signed over the escrow it starts after and naming the escrow the next
starts after, so no number of payouts makes a listing larger than the 4 MiB
a wallet reads. A page is answered from the service's book and its copies
of the accounts alone: a listing looks nothing up and never waits for the
accounts' lock, which a claim holds across its sweep and the poll across one
account's lookups at a time, so a full page answers well inside a wallet's
30 s request deadline however slow the proof services are, and a wallet
always gets the page's `next` and moves on. What a lookup would have shown is
found where it matters: an account its sender took back that the service
has not seen is listed waiting until a claim of it finds the key spent
(`410 taken_back`, recorded, and listed so from then on); a claimed
account's sweep is finished by its claim and the poll, whose progress the
next page reads from the account's keyfile. `WalletService::collect_payouts`, which `claim_tips` runs
first and a frontend's sync runs for the handle linked to the wallet and
every handle linked to it before, reads the pages in turn (at most 1 000 a
call), receives each listed handoff as any handoff, and once a payout's coin
is credited in the wallet, and so saved, tells the service — a page's
payouts before the next page is read, in `received` calls of at most
`names::MAX_RECEIVED` (1 000, the most the service takes in one) — which then
drops the account's record and keyfile. A payout is reported settled
(`PayoutState::Credited { acknowledged: true }`) only once the service
answers that call; one whose acknowledgement failed is reported credited
and not acknowledged, is still listed (and counted against the service's
`max_escrows`), and is acknowledged again by the next collection, which a
frontend keeps running for its handle until the service lets it go. A
claim's answer, when it carries the sweep's handoff, and every listing of a
payout name the sweep's coin (`ClaimAttempt::coin`, `Payout::coin`): once
the service lists a payout no more (acknowledged by another copy or tab of
the wallet, say), `Wallet::has_received` on that coin still tells whether it
is in. A payout to an address the wallet
has not issued (a wallet restored from a keyfile saved before its claim) is
taken up from its hint: the wallet unmasks the index with the payout's
address, checks the address is its own at that index, counts its addresses
issued up to it and saves that before it receives the payout again — one
derivation, however far ahead the address is. So the wallet keeps nothing about its claims: a claim whose answer
is lost, refused, timed out or never sent, a restart at any point, a save
that fails after the claim (the coin is credited again next time and only
then acknowledged), or the claimant being away for any length of time
leaves the payout listed until the wallet has it, and the escrow either
waiting (claim it again, on another fresh address), claimed (its payout
listed), or closed. A claim delayed in flight and verified after another
claim of the same account finds it claimed; one verified first made the
sweep the listing shows. A claimed account is listed only to the key that
claimed it, so a listing grows only with the caller's own unacknowledged
payouts: a wallet that replaced an earlier binding of the handle
(`replace`) does not see accounts the earlier key claimed, and the earlier
key can still list and acknowledge its own payouts (and nothing else),
though the handle is no longer bound to it. So collection does not depend on
the binding: `collect_payouts` and `name claim` for a handle bound to another
wallet since still bring this wallet's payouts in, and once none is owed to
its key there the service refuses the call (`403 key`, or `404
not_registered`), which is how a frontend knows to stop asking (the key, no
longer bound, can claim nothing new there).

Nor does it depend on knowing the handle. `WalletService::collect_owed`
asks as no handle (`-`, as `/names/issued` does): the service then lists
the payouts the signing key claimed under every handle, each naming its
handle, and nothing else (no waiting tip, no other key's claim), and takes
acknowledgements signed the same way. A wallet restored where its handles
are not known (a fresh browser, a CLI restore) so finds every payout owed
to its key by the key alone, and one to an address past those its keyfile
or the upload hint counts is taken up from the claim's hint as any.

**Invariants.** The service holds:

- an escrow record exists only for an account its copy has credited with
  the tip's coin, from the sender's proof;
- an account is swept at most once, to the first claim recorded, and the
  claim is recorded before the sweep is signed;
- a claimed account's record and keyfile, and so its payout, are kept until
  the key that claimed it acknowledges the payout credited, however long
  that takes, and only that key can make it go;
- a record goes otherwise only once its keyfile can move nothing: an account
  taken back by its sender a week after, an account held past its expiry a
  week after that expiry;
- an account's expiry is the one quoted to its sender when it was taken;
- a pairwise bundle's address is handed out once, ever, and no address
  handed out or replaced as the last resort is taken again in either role;
  an address is held in one role by one name at a time, across all names,
  and `used.bin`'s records stay whole through a short write or failed sync;
- a key's upload hint only moves to a higher address, and is kept by key,
  whatever becomes of the handles and accounts it was bound to, at most 8
  per X account (above).

The service also serves a listing in pages none larger than a wallet reads,
each answered without a lookup or the accounts' lock (so within any
wallet's request deadline), and a page's acknowledgements fit one
`received` call.

The claimant holds: nothing about its claims but the addresses it issued,
each saved before a claim names it, and each claim's hint, which the
service keeps for it; it acknowledges a payout only once its coin is
credited and saved, and counts it settled only once the service confirms
that; and it collects a handle's payouts for as long as the service lists
its key any there, whoever the handle names now. A frontend
that keeps the handles to collect on (the web app's linked and owed
handles) saves a handle before it claims for it, and claims nothing when
that save fails; changes both records only by a read-modify-write of the
pair as saved, under one lock, bound to the wallet it was decided for; adds
the handle a link leaves to the owed list before the link changes; takes a
handle out of both only once the service owes its key nothing there; and
collects right after a claim and again within seconds while a payout is
arriving, so a credited payout is acknowledged promptly and no handle owed
a payout drops out of its records. A payout to
any address of its own, issued in its keyfile or not, is found from the
hint at once.

The sender holds: a tip is counted handed over only on the service's
success, and its coin proof is kept until its account is closed (spent,
taken back or refunded); a take-back's sweep, the escrow account's keyfile
that proves its coin, is kept until that coin is credited in the sender's
wallet, never only until a courier has it.

The sender's wallet keeps, from the ratchet that finalised the tip, the
tip's coin proof in its escrow record. A **take-back**
(`WalletService::take_back`, `glass wallet tip-take-back`) names one tip by
its escrow account (`Tip::escrow`; `--escrow`, which `glass wallet tips`
lists), or, with none, every tip to the handle still in escrow — a
frontend's row takes back its own tip alone. It re-derives the escrow
account, credits it that proof (or, without one, whatever its courier still
holds), and sweeps its coin to a fresh address of the sender's, issued once
the tip is found credited to the account and saved with the signed sweep
(and kept in the record, `Escrow::refund`, for the next attempt should
this one stop before signing),
in a request naming the escrow's courier (the one its record names, the
service's): the refund is credited from the escrow account's own handoff,
so the sender's own courier, or having none ("No courier"), does not
matter, and a tip into escrow needs none at send time either. A take-back
that finds the tip not credited yet issues no address. A tip not final yet is not credited to the account, and a
take-back of it sweeps nothing and fails with `Error::TipsLanding`, the
record left open. The escrow account's storage is its record in the
sender's keyfile: every save it makes writes the account into the record
and saves the sender's keyfile before it returns, so its signed sweep is in
the sender's storage before the sweep is submitted, as `publish` orders it
for any wallet. The record keeps the account without its seed
(`Wallet::escrow_record`: what a backup holds of a wallet before it is
sealed), and the sender derives the seed again from its own whenever it
reopens the account (`Wallet::escrow_account`), so neither the sender's
keyfile nor its backup holds an escrow account's seed. A keyfile or backup
whose record keeps an escrow account that does not open (cut short, or
another account's) is refused on load, never read as a record with no sweep,
which a take-back would start afresh over; a take-back or refresh that
cannot open a kept sweep fails and leaves its bytes as they are. A backup
holding a signed sweep is replaced only by a copy that shows, on its own
evidence, what became of that sweep: the same escrow account kept, saved as
late or later; every coin the sweep paid credited (the refund is in); or
that very sweep recorded as the one that lost (`Wallet::lost_sweeps`, and
the record's `EscrowState::TakeBackLost`, recorded only when this copy's own
resumed sweep found another sigil under the account's key). The lost
sweeps' coins are kept apart from the escrow records, which go to make room
for new tips, so that evidence outlives its record: at most 200
(`LOST_SWEEPS_KEPT`), the oldest going first, so only a backup still holding
a sweep that lost before 200 later ones did can no longer be replaced by
this copy. A record merely closed, or gone, is not enough: a copy that only
saw the escrow account's key spent cannot tell its own wallet's take-back
from the handle's claim, so it never replaces the backup that holds the
sweep or the refund it is owed (`Wallet::precedes`, [Backup and
restore](#backup-and-restore)). A take-back cut short anywhere — a crash between signing
and submitting included — resumes from that record: it resends the same
sigil, never signs the account's key twice, and hands the coin over once
the sweep is accepted again. The sweep's coin is credited to the sender
from the escrow account's own handoff of it — pending its sigil at once,
its proof once the sweep has landed and the account ratcheted — not left to
the courier it is delivered to, and the record keeps the account's keyfile
until the sender's wallet has credited that coin (`TakenBack::credited`): a
sender away past its courier's retention still has its refund.
`refresh_tips` finishes a take-back not credited yet, or cut short. One cut
short after its sweep landed finds the saved account finished and completes
there, crediting the coin if it is not in yet and reporting what the sweep
paid, rather than sweep the empty account again. A record
left by an attempt that stopped before signing is dropped and the take-back
starts afresh.

**Expiry.** `[names] escrow_days` (default 14, as set when the service
took it: the deadline it quoted is kept with the account) after the service
took an escrow account never claimed, the service refuses to sweep it (`410
expired`), and the sender's wallet takes it back by itself:
`WalletService::refresh_tips` takes back every open escrow past the expiry
it recorded, handed over or not. It also hands the service each final tip
not handed over yet, and records a tip **spent** (`EscrowState::Spent`)
when its escrow account's first key is in the ledger, on evidence the
pinned validator attests, without this wallet having spent it.
`WalletService::tips` lists the escrowed tips — the sent payments to escrow
addresses — with their handle, time, amount and status: landing, waiting,
spent, taken back, or refunded (taken back past expiry).

**What a sender knows.** Each closed state records only what this copy of
the sending wallet has evidence for. Taken back or refunded: this copy's own
sweep landed. Spent: the account's key is spent by a sweep this copy did
not sign, which is either the handle's claim (the service's sweep) or a
take-back by another copy of the same wallet: the ledger shows a key spent,
not whose sweep spent it, so the wallet says neither (the web app shows
"Claimed or taken back"; `glass wallet tips` "claimed, or taken back
elsewhere"). Take-back lost (`EscrowState::TakeBackLost`, shown as spent):
this copy's own signed sweep found another sigil under the key, which again
may be the claim or another copy's take-back; the record names the sweep
that lost. The service tells a sender nothing that tells these apart for
good: a hand-over made again is answered alike for an account held and one
claimed, `410 spent` covers a take-back and a claim already acknowledged,
and `410 taken_back` follows only a claim that found the key spent, so the
wallet goes by its own evidence alone.

**Claim and take-back race.** Both are sweeps of the same account by two
copies of it, signed under its first key. Whichever lands first wins; the
other copy then finds that key spent and fails cleanly: the service answers
the claim `410 taken_back`, lists the tip so with no payout, and the
sender's take-back reports `Error::AlreadySwept` and records the tip spent,
or, if it had signed a sweep itself, its take-back lost, naming that sweep.
Until the winner lands, the loser may see `PublisherConflict`,
which is not final. Escrow accounts and their tips are otherwise ordinary
payments.

**A second coin to an escrow address.** This wallet never pays an escrow
address twice, and nothing promises anything for a coin someone pays to one
by hand: the service credits an account from the one proof its sender
hands over (another coin's proof is `409 funded`) and never pulls the
courier, and a take-back credits its own tip's proof. Such a coin is never
swept by either copy, and once the account's key is spent and its keyfiles
are gone, it cannot be recovered.

**Abuse bounds.** The service holds at most `[names]
max_escrows_per_handle` (default 100) escrowed tips waiting for one handle,
and `max_escrows` (default 10 000) in all, held or claimed with a payout not
yet acknowledged: past either a new escrow is refused (`429 full`) and its
sender, which keeps the tip and its proof, hands it over later or takes it
back at its expiry. A tip is one account now, so these count tips: the
per-handle bound lets 100 senders' tips wait for one handle at once (a
handle's owner who signs in claims them all in one go), a hundredth of the
total, so no one handle fills the service. A claimant that never
acknowledges its payouts keeps them counted against `max_escrows` for good;
at that bound the service takes no new escrows until its operator raises it.
It keeps at most `max_bundles` (default 20) unused bundles per name, the
upload hints of at most 8 keys per X account, and 32 bytes for every address it
has handed out (above), which grows only as wallets upload. A
wallet keeps at most 200 escrow records (the oldest closed one goes first,
whatever its handle, never one being swept; epochs are counted apart, so a
closed record is never kept for its epoch), so at most 200 tips open or
being taken back at once: a tip that would need a 201st record when none
can go is refused before anything is paid (`Error::EscrowsFull`), rather
than save a keyfile the wallet would not load. It keeps the coins of at
most 200 lost take-back sweeps apart from them (above), at most 500 kept
bundles and 500 bundles let go of. One call of `claim_tips` claims at most
`MAX_CLAIMS` (100) tips, each accepted one, and each whose outcome is
unknown, on an address of its own, however many the service lists; the
rest wait for the next call.

**The service's data directory.** `[names] data_dir` holds three things
that are only right together: the registry (`names.json`), `used.bin` and
`escrow/` (the escrow accounts' keyfiles). The service starts only on a
directory that is new or whole and consistent. New means no `names.json`, no address
recorded in `used.bin` and nothing in `escrow/`: a first start writes
`escrow/` and `used.bin`, then the registry, empty, last, so a first start
cut short is new again, and a registry with nothing in it is still a
registry. Whole means `names.json` reads, `used.bin` and `escrow/` are
there (never created afresh beside a registry, which would let an address
handed out be handed out again), and every escrow held or claimed has its
keyfile; consistent, that `used.bin` starts with the records the registry
names (`used`: their count and SHA-256). The order of writes makes every
stop safe: an address is appended to `used.bin` and synced, then the
registry naming it is written (atomically, by rename), then the answer is
sent. A stop before the append finishes leaves a torn record, cut at the
next start, beyond what the registry names; a stop after it and before the
registry leaves `used.bin` longer than the registry names, which starts
(the address was never answered, and is never handed out); a stop after
the registry is the consistent state. None leaves the registry naming a
record `used.bin` lacks, which is what a `used.bin` older than its
registry (restored from another backup) looks like, and is refused. Only
what is not there counts as absent: a directory or file start-up cannot
read (permissions, say) is refused, saying to give the service's user
access, never taken for empty. Anything else is refused at start-up,
nothing changed, with what to do: restore `names.json`, `used.bin` and `escrow/` together from one
backup, or move the whole directory aside to start afresh (the escrowed
tips' senders then take them back with their own copies). The poll
removes an escrow keyfile no record names (one credited by an upload
whose record was not saved) only when it reads as an account that never
signed a sweep; one that holds a sweep, or does not read, is kept and
logged once, so no keyfile that may hold an unacknowledged payout is ever
removed but by its claimant's `received`, and an upload that finds such a
keyfile answers `410 spent` and leaves it. The directory must lie apart
from every directory another component may move aside or wipe: the
faucet's `data_dir` (its `wallet/` is set aside on a keyfile format
change) and the `data_dir`s of `[publisher]`, `[vrpc]`, `[archive]`,
`[bridge]` and `[courier]` in the same config. Each is compared where it
resolves on the filesystem (absolute, symbolic links in the part that
exists followed, `.` and `..` taken a component at a time), so neither
lies inside the other however it is written (a path that cannot be
resolved, a directory on it unreadable, is refused); otherwise the start is
refused, naming both, and the operator sets `[names] data_dir` to a
directory of its own. `glass faucet` checks all of this configuration
(`Names::prepare`) before it creates, locks or sets aside anything of its
own, so a refused one leaves every directory as it was.

**Trust.** The service is trusted with what it holds, and this is a
prototype on test funds:

- An escrowed tip is in the **full custody** of the service until it is
  claimed: whoever runs it can sweep every escrow account it holds, and
  whoever reads its `data_dir` can too. The secret also leaves the sender's
  wallet for the service's in the request body; neither side logs it.
- A claimed tip's payout is in the service's hands until the claimant has
  credited it: the service could withhold the handoff, though not spend the
  coin, which is the claimant's once its sigil lands.
- A tip is **revocable by its sender** until it is claimed: the sender derives
  the secret from its seed and can take the tip back at any time, and does so
  by itself once it expires. A claim is final only once its sweep lands.
- The service learns, for escrowed tips, the handle, each tip's amount and
  timing (it holds each account); for each lookup, the handle and when it was
  asked, from where. It links a registered handle to its name key (a key
  used for nothing else), and it can withhold, reorder or substitute
  bundles — a sender checks only that a bundle is signed by the key the
  service itself named.
- The registrar's binding is as good as the X sign-in and the code's
  delivery: the sign-in binds nothing by itself, its callback finishes only
  in the browser that started it (the faucet's state cookie), and only a
  wallet that presents the resulting one-time code under its own name key's
  signature binds the account. The code travels in the fragment, so it
  reaches neither the app's server nor its logs; whoever reads it within its
  ten minutes (a script on the app's page, the browser's history) can
  register it first.

**X profiles.** With `[names] profiles` set (staging: `https://x.com`), the
service also answers who a handle's X account appears to be: its display
name, its handle in X's case and its picture (`GET /names/profile/<handle>`
and `…/picture`, [API.md](../API.md#names); `crates/cli/src/profiles.rs`), so
a sender sees whose handle they are tipping before the slide. It uses no X
API: it fetches the public profile page logged out and reads its
link-preview tags (`og:title`, `og:image`), as a link preview does, with a
User-Agent that says so. Those tags are not a contract and may change or
vanish at any time; the lookup then answers `unavailable` and the wallet tips
the bare handle, so tipping never depends on it. The service makes every
request to X and relays the picture, so the sender's browser never reaches
X; the service learns which handle is looked up, as it already does from
every tip's lookup. A name and a picture are display only and prove nothing
about who holds the handle: the handle is the identity a tip pays and a
claim must sign in as. That holds for a tip into escrow, which whoever
holds the handle claims. A registered handle's bundles pay the account the
handle was bound to when it signed in, which may since have renamed and
left the handle to someone else whom X's live profile would show: a
frontend shows a registered handle with the display name the registrar
keeps for that account (`Resolved::Registered`'s `name`, bound to the X id)
and no picture, never the handle's live profile, and still refuses a
handle X says does not exist. To keep the service from being turned on X or on
anything else: the handle is checked before any request, pages come only
from the configured base and pictures only from `pbs.twimg.com` over https
(no redirect followed), bodies are capped (1 MiB a page, 512 KiB a picture,
JPEG, PNG, GIF or WebP only), answers are cached in memory for a day (10
minutes for an account X says does not exist, 2 000 handles at most),
concurrent lookups of one handle share a fetch, and at most 30 pages are
fetched a minute in all. Nothing is written to disk. Unset, the lookup is
off and answers `503 unavailable`.

## Backup and restore

The account is backed up, encrypted, at a courier after every change, so the
12 words alone restore it (`crates/wallet/src/{wallet,service}.rs`,
`crates/core/src/backup.rs`).

**What it holds.** The backup is the keyfile's account record — the bound ID
accumulator, the account state and its validity proof, the plaintext coins
behind the accumulator roots, the pending sigil as prepared with its receipt,
the last finalisation, the pending incoming coins, the rotation index, state
blind, issued-address counter, history and
revision — and never the seed, the BIP39 entropy or any private key: the keys,
salt and address blinds re-derive from the seed and the record
(`Wallet::seal_backup`; a test checks the plaintext holds none of them). Its
plaintext is versioned by the keyfile format; a backup in an older format
does not restore (`WalletError::OlderBackup`), and the next upload replaces
it.

**Size.** A courier keeps backups up to 1 MiB (`MAX_BACKUP_BYTES`). Each
payment adds about 200 bytes (its coin, its ratchet, its history row), so
some 4,000 payments fill it. The history is not needed to resume, only the
coins and ratchets are, but it stays in the backup, since a restored wallet
is expected to show it. A backup over the limit is refused (`413`,
`Error::BackupTooLarge`), which the CLI warns of after each command and the
web app shows as "Not backed up"; the keyfile still holds the whole wallet.
The service then reports that error without sealing or uploading the backup
again until the wallet next changes.

**Keys.** From the seed alone, not the accumulator, so the words find the
backup that holds the accumulator: a backup signing key
`H(0x08 ‖ seed)` (`IDSeed::backup_key`), whose x-only public key names the
backup, and a cipher key `H(0x09 ‖ seed)` (`IDSeed::backup_cipher_key`). One
seed has one backup.

**Encryption.** XChaCha20-Poly1305 under the cipher key, a fresh random
24-byte nonce per backup, and the backup's public key as associated data; the
stored bytes are the nonce and the ciphertext.

**Upload.** Each save counts a revision. Account, ledger-state and link
changes mark the backup due, as does the start of each session. A change
kept in memory after a save of it failed (`WalletService::save_unsaved`) is
backed up by whichever save then writes it, a metadata-only save
included, and a failed save that storage, read back, shows took the change
marks the backup due as a successful one does. While such a change is
unsaved, `back_up` saves it first and uploads nothing if that fails, so the
backup is never ahead of the keyfile. An automatic
cross-tab reload uses `WalletService::reopen`: if all wallet state except local
lookup bookkeeping and revision matches the existing instance, it retains that
session's backup state, including an upload still owed after a failure. A real
wallet change starts with a backup due. A fresh `open` retains the normal
once-per-session upload. A save that only records unsuccessful publication
lookups updates local retry progress without making another backup upload due.
Its revision preserves ordering when a later account or link change is backed up.
`WalletService::back_up` uploads it to the network's backup courier
(`Network::backup`; the CLI's courier, the web app's `network.json` courier
whichever courier the user names) with `PUT /backup/{key}` ([API](../API.md#courier)):
the hash of the backup it replaces (all zero for the first), a BIP340
signature by the backup key over `H(0x0a ‖ key ‖ previous ‖ H(backup))`, and
the backup. The courier replaces only the backup the upload names, so an
older signed upload (the backups are public) cannot be replayed over a newer
one. Like `deliver_pending`, `back_up` is best effort: the CLI calls it after each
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
to this wallet or an earlier state of it (`Wallet::precedes`: the same account,
fewer saves, every ratchet, coin, address and transfer it records also
recorded here, and its pending sigil, if it holds one, ratcheted on here or
still pending here under the same key, as itself or re-signed at another
anchor; only the ledger tells a re-sign from a diverging copy's own sigil;
no more escrow accounts opened; and every take-back sweep its escrow
records hold signed accounted for here, on this copy's own evidence: kept as
the same escrow account saved as late or later, or every coin it paid
credited, or that sweep recorded as the one that lost, whether or not its
record is still kept — never merely closed or gone, [Names and
tips](#names-and-tips)), or opens
under this seed but holds an older format (an older
version's backup, `WalletError::OlderBackup`). Anything
else — a copy of the
wallet that moved on its own way, a copy holding a sigil under a key this
wallet has neither ratcheted on nor signed under (which only that backup may still record, and without which the account
can neither ratchet nor sign again), a newer format, or a backup of this
format that does not decode — is
`Error::BackupConflict`, and the backup is left in place. `precedes` orders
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
says so only while no tab has taken that wallet as the user's.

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
record as paid a coin no transaction could pay. Then one coin, one `publish`, and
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
after reload. A paid reply, from polling or claim submission, must also name the
withdrawal's own payout key, script and value; a mismatch returns `WrongPayout`
before recording the acknowledgement or outcome. Hex fields are compared as
decoded bytes. Polling continues past failed requests and invalid replies, saves
valid outcomes for the other withdrawals, then returns the first error. A save
failure takes precedence over reply errors. The acknowledgement authenticates
the claim key; the reported outcome still relies on the configured endpoint's
transport integrity.
The recorded outcome is **paid**, with
the time the bridge recorded the payout (the bridge does not tell where on the
ledger the coin was finalised: a paid claim's key is public, in the payout's
`OP_RETURN`, so that would tie the L1 payout to a ledger block for anyone);
**expired**,
no retained inclusion was found and the anchor is now stale (on a pruned
node the sigil may have landed earlier); or **rejected**, the bridge could not
complete the proof from the landed sigil. An unpaid pending claim, including an
acknowledged or rejected one, may be replaced by a verified pending handoff at a
later exclusion ordinal, or a completed proof of the same coin. The ordinal is
the bridge's own ledger's for the handoff's exclusion root: a pending claim
whose root that ledger has not had, or whose stated ordinal differs from the
ledger's, is refused, so a later handoff takes a sigil signed over a later root
and its receipt, and an unlanded claim expires by the ledger's count. A held completed
proof may be replaced by a different verified completed proof only when the
held anchor lacks complete publication evidence and the replacement anchor has
it. Merely changing proof bytes does not append another synced claim record.
The withdrawal key stays the same; replay replaces that key's unpaid record,
so reopening preserves one claim and a paid key can never be replaced. A
verified retry of a paid coin returns the stored acknowledgement and paid
outcome with `new: false`, without writing another record or paying again.
This lets `wallet withdrawals` recover an acknowledgement lost before payment,
including after wallet reload, using either the pending handoff or its completed
proof; the wallet verifies and persists that acknowledgement and outcome.
The script policy is an admission check on a coin the bridge holds no claim
for. Once the bridge holds a claim for a coin, that key was admitted under the
policy in force when the coin was spent: after a restart with a raised minimum
or a removed script type, an identical retry still returns the stored
acknowledgement, an expired or rejected attempt can still be replaced and paid,
and a paid outcome can still be recovered. Such retries keep the handoff,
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
Claims with completed proofs wait for complete publication evidence; if that
evidence is absent or rewound, the claim stays unpaid and may be replaced by
a verified proof whose anchor has complete publication evidence. No timeout
can establish that the coin never landed.
The claim log syncs every record before applying it, recovers an unterminated
last line on startup, and refuses malformed complete lines. A log write failure
blocks further appends until restart and makes `/health` return HTTP 503.
Depth counts only from a verified L1 location carrying the complete canonical
block at the coin proof's anchor. A pending handoff must also name a sigil in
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
with the completed proof after ratcheting clears the failure if it succeeds.
Bad acknowledgements and wrong claim keys remain hard errors, as do local
wallet and persistence failures. Once the withdrawal is persisted, publication
errors also carry its id and key and explicitly warn against repeating
`withdraw`: run `wallet publish`, `wallet ratchet`, then `wallet withdrawals`
to recover the existing payment. A publication error does not establish whether
the publisher accepted the sigil. The opening and signed state remain persisted;
a publication retry resends that signed state rather than creating another coin.
The CLI is `wallet withdraw --to <address|hex script> --amount <sats>` and
`wallet withdrawals`; an address is checked against the DA chain's network
(signet for Mutinynet, regtest for `da = "regtest"`). Both Bitcoin test chains
use the `tscsv` payment-request prefix; only memory DA uses local `rscsv`.
Raw hex scripts have no address-network check. A memory ledger accepts
addresses from any network.

### Lightning withdrawals

`WalletService::withdraw_lightning_with` takes a signed BOLT11 invoice and the
amount chosen in Glass, in whole satoshis. The receiver creates an invoice in
their Lightning wallet without entering an amount, then pastes it into Glass
and enters the amount there; or the invoice names exactly the chosen amount,
which is what a Lightning address's LNURL-pay service hands out when asked for
that amount. The browser wallet withdraws to Lightning addresses this way: the
bridge resolves the address and fetches the invoice
([API](../API.md#lightning-addresses)), and the browser checks the invoice
before withdrawing to it ([web app](../web/README.md#lightning-withdrawals)). The bridge advertises Lightning
support and its network in `/status`; the wallet checks that capability, the
pinned bridge identity, invoice signature, network, expiry, positive amount,
millisatoshi overflow, and the bridge's value bounds before making a coin.
The invoice must have at least ten minutes of lifetime left
(`MIN_INVOICE_LIFETIME_SECS`): the bridge pays only after confirmation depth,
and an invoice that expires during that wait leaves the coin spent and unpaid.
An invoice naming any amount other than the chosen one, a fraction of a
satoshi included, is refused (`AmountMismatch`); so is a coin of another
value in a claim for it, at the bridge (`WithdrawalOpening::validate_amount`,
part of `WithdrawalClaim::verify`). The bridge then pays such an invoice
without an amount of its own, as LND requires, and still checks the paid
amount against the coin's. A clock is required for expiry checks, including
in the browser.

The CLI accepts the invoice in `--to` and the chosen sats in `--amount`:
`wallet withdraw --to '<BOLT11 invoice>' --amount 12345`.
`wallet withdrawals` follows the saved claim, including after a reload or timeout.

The coin amount is the exact amount the Lightning recipient receives. Routing
fees are sponsored by the bridge, up to its advertised cap. The opening holds
the canonical invoice and a fresh salt, under the distinct Lightning withdrawal
hash domain; the coin leaf and acknowledgement also bind the chosen amount.
The invoice is retained in the keyfile before publication, and retries reuse
that same withdrawal rather than creating another payment. Each invoice is
single-use: the wallet rejects a payment hash already in its withdrawal history,
and asks the bridge's `POST /lightning/check` whether the invoice was claimed or
paid before spending. The check reserves nothing; concurrent use of one invoice
can still leave a second claim unpaid, so request a fresh invoice for each
withdrawal.

The bridge waits for the existing own-ledger verification and DA confirmation
depth before attempting a Lightning payment. `LightningPending` means the Glass
coin is final but the Lightning payout is still unpaid; it is kept across
reloads and continues polling. A reported `Paid` result must match the original
key, invoice and amount and supply a preimage whose SHA256 equals the invoice's
payment hash. A timeout is not proof of payment failure. The bridge recovers the
original attempt by payment hash instead of creating a fresh payout.

Invoice expiry can happen while waiting for finality or routing. After the coin
is spent, its invoice cannot be changed, and there is no automatic refund or
replacement-invoice mechanism. The pending status retains the reason for
operator recovery. Use an invoice with enough lifetime for confirmations and
routing. Mutinynet is a custom Signet: its BOLT11 prefix does not distinguish it
from another Signet, so the Lightning node and receiving wallet must both be
configured for Mutinynet.

Consensus version 12 adds the typed opening and Lightning claim encoding while
preserving the on-chain commitment preimage. Accepting invoices that name the
coin's amount changes no hash preimage or encoding: the opening still commits
to the canonical invoice text, and the coin leaf binds the amount as before.
It widens admission only. A wallet or bridge without it refuses such an
invoice before the coin is spent (the bridge at `POST /lightning/check`), and
keyfiles and claim logs holding one are not readable by it; the protocol has
no users yet, so neither format number changed. Wallet keyfile and backup format
23 store typed openings and Lightning pending state; older formats are refused
without migration. This remains an unbacked, unaudited test-funds demo with stub
recursive proofs; Lightning payouts use the bridge's separately funded channels.

Earlier withdrawal compatibility: consensus version 11 introduced the three
on-chain withdrawal hash domains and claim/acknowledgement encodings over version 10. Sigil ingestion
rules are unchanged, but repository versioning policy versions these protocol
formats together: all wallets and services must match, and existing node data
directories must be rebuilt. Keyfile format 20 adds withdrawal state to format
19, format 21 the withdrawal token of an unacknowledged claim, and format 22
drops the DA height and confirmations from a paid outcome; older
formats are refused.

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
durable; so storage is read back before the coin is called unmade. If it
holds the wallet without this withdrawal, the coin was never saved: the
wallet goes back to what it was, the token with it, and the failure is an
ordinary one, so nothing counts the token as used for a coin a reload would
not have. If it holds the withdrawal, or cannot be read, a reload may find
the coin: the wallet keeps it and the failure names the payment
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
the coin proof's account validity rests on the PCD stub
([status](status.md)), and this demo's bridge by default records the payout
it would make rather than paying BTC, since nothing backs the ledger's value.
A bridge run with a funded payout key does broadcast it, from that key's own
balance ([API](../API.md#payout-transactions)); the wallet's `withdrawals`
still reports the recorded payout, and the transaction's id is read from the
bridge (`GET /claims/{key}`). The
wallet trusts the bridge for liveness as deposits would trust it for custody;
the acknowledgement and the coin proof are its evidence of an unpaid claim.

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
the faucet page relays only selected actions and public login outcomes. See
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
queues it. A retry of an address already queued is accepted without another
entry; a retry of an address in persisted sent history is accepted without
another payment (a previous claim's payout also counts), and schedules re-delivery
of that address’s existing transfer proofs. Settlement includes previously
Delivered transfers on this explicit request: a courier acknowledgement does
not establish that the recipient received the coin, and its proof may have
expired while the recipient was offline. Recovery reuses the transfer and coin
identifier, never creating another coin or sigil. A proof is built from the
current account state when first prepared; it need not match the first delivery's
bytes after a later payout. Within one recovery request, each prepared proof is
retained across failures, and each successful transfer is removed independently.
Retries during an active recovery coalesce without restarting completed transfers
or resetting its budget. The batch keeps only the transfers selected when that
recovery starts; later payouts to the same address follow normal delivery.
Requests coalesce by address (at most 1,000). A request ends after twelve upload rounds
or two minutes from its first HTTP upload, whichever comes first, releasing
capacity even when the courier keeps rejecting uploads. A queued request does
not spend attempts or expire while waiting for its first turn. Each active
recovery schedules its next attempt at least five seconds after the preceding
attempt finishes; another address's request cannot advance that schedule.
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
the address, not the request text: changing its memo does not bypass it. The existing sent history
preserves the decision across restarts, including pending publication and
failed delivery. An unpaid queue lost on restart can be requested again. This
is per address and per faucet wallet lifetime, not per person; resetting the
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
faucet has already paid to the requested address. The cache is rebuilt from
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
This adds work per lookup and does not verify wallet ownership: knowing an
address still permits reading its targets after solving the challenge.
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
exact recovery targets. Targets establish receipt at this address, not payout
purpose; a legacy claim can have suppressed the separate welcome payout.
The faucet deduplicates every payout kind to an address, including historical claims,
so recovery of an older shared address does not promise another welcome.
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

Wallet keyfile and backup format 25 add the verified X account ID to signup
tip escrow records. A signed-up account can claim the escrow after a handle
change. The sender keeps the ID with the escrow so handover after reload
uses the same claimant identity. Signup batch digests also include the
account IDs, so retrying with the same invitation ID either returns the
original payments or refuses a changed batch. No ledger commitments,
payment proof formats or consensus rules change. The names registry uses
format 2 for the account-bound claims. Format 1 registries are refused.

Format 24 added the escrow records of tips to X
handles, one per tip with its coin proof, the count of escrow accounts
opened and the coins of lost take-back sweeps, the bundles kept for
registered ones, the handle a sent payment tipped and the tip list it
belongs to ([names and tips](#names-and-tips)); format 23 added typed Lightning withdrawal openings and
pending payout state; format 22 keeps only the recording time of a paid
withdrawal, without the DA height and confirmations the bridge no longer
tells; format 21 added the withdrawal token an
unacknowledged claim goes to a gated bridge with; format 20 added withdrawal
openings and settlement
outcomes to format 19's prepared sigils, pending incoming candidates, independent
confirmation progress, completed-proof and successful-handoff delivery, and
per-publication retry metadata. Formats 18 and 19 introduced the independent
delivery flags; older formats lack the combined recovery state. All formats
through 24 are recognised as older from their format prefix and refused without
migration. Keyfiles and encrypted backups use the same versioned account record.
Retry metadata and the refresh cursor change no account proof, signed pending
sigil, receipt or coin witness. The deterministic format-11 history fixture in
`crates/wallet/tests/fixtures` covers refusal of earlier history encodings.
