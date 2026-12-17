# Protocol formats and payment objects

Read for bundle, sigil, coin, or hashing changes. See the local
[protocol specification](spec.md) and [implementation status](status.md).

## Vocabulary

The spec calls non-inclusion proofs **exclusion proofs**, inclusion proofs
**publication proofs**, and the old Finalise relation **Ratchet**. Ledger and
HTTP APIs retain `non_inclusion` / `inclusion`; relation and coin types use
the spec's vocabulary. Keep these names at their existing boundaries until an
API change warrants a coordinated migration. The wallet SDK's `publish` signs
and submits the sigil; its `ratchet` applies the published transition and
rotates keys.

## What a client posts

Under L1 sequencing the unit written to DA is a **bundle**: `Bundle { publisher, sigils, response, sig }`
(`claim::sigil`) — the sigils a publisher collected, annotated with its x-only
identity and BIP340-signed over a fixed canonical preimage
(`bundle_signing_message`, protocol format, below). Under validator
sequencing the unit is a [batch](#batches) of blocks, each carrying only its
sigils' anchor groups (no publisher key, signature or response, since the
validator is the publisher and signs each block itself), and the batch holds
one aggregate for all of them.

Wallets submit ordinary 64-byte BIP340 signatures. The publisher checks each
submission, sorts by anchor and then nullifier, and half-aggregates the sigil
signatures across the entire bundle (under validator sequencing, across the
entire batch). Each ordered BIP 458 input consists of
the x-only nullifier key, the 32-byte sigil signing digest, and the original
signature. Each entry retains its public nonce. One shared scalar replaces the
individual response scalars. Receipts still cover the original signed sigil.
A group names its anchor by the anchor's leaf count `n`, never its root: the
signing digest is over the anchor's signed root, which the publisher and every
node read from their own history at `n`, so a sigil signed over another
history fails its signature check there.
The construction follows [BIP 458](https://github.com/bitcoin/bips/blob/master/bip-0458.mediawiki),
including the `BIP0458/randomizer` tag and the first coefficient of one.

```text
group   = anchor_n_le64 ‖ count_u8 ‖ (nullifier32 ‖ commitment32 ‖ nonce32 ‖ tag16){count}
body    = aggregate_response32 ‖ group+
bundle  = publisher32 ‖ publisher_sig64 ‖ body
publisher signing digest = H(0x26 ‖ publisher32 ‖ body)
```

Ingest verifies the publisher signature and the aggregate for the complete
ordered set. An invalid aggregate rejects the entire bundle, and so does a
group whose count is past the ledger's tip, since no root there checks it. With a valid
aggregate, L1 sequencing still applies freshness and uniqueness per sigil.
Validator sequencing verifies one aggregate per batch, rejects the entire
batch if it fails, and then requires every entry of each block to be
admissible and the resulting root to match the signed block. In the permissioned iteration ingest also
**pins the publisher**: under L1 sequencing every node is configured with the one publisher key whose
bundles count (`LedgerConfig::publisher`, `[publisher] pubkey`; the spec's
publisher key, a [consensus parameter](spec.md#parameters)), and a validly
signed bundle under any other key is rejected whole. Under validator
sequencing the publisher is the validator (`LedgerConfig::pinned_publisher`):
only blocks the pinned validator signed count, and `[publisher] pubkey`, if
set, must be the validator's key. The DA layer is open, so
anyone can write a bundle; pinning keeps everyone else's bundles from landing
sigils or advancing the ledger, which the publisher relies on to promise
inclusion. That protection holds only while the pinned key is private. A publishing
node whose `[publisher] secret` (and `SHIELDED_CSV_PUBLISHER_SECRET`) is unset signs with a fixed demo key that anyone with
the repository has; it warns at startup, but it pins that key, so such a node is **not
actually permissioned** — anyone can sign a bundle it accepts. The shipped
`deploy/shielded_csv.toml` sets no secret and has this property until one is provisioned
(the deploy job writes `SHIELDED_CSV_PUBLISHER_SECRET` to the node's environment file when the repository has that
secret, and `pubkey` must then be changed to match).
The signature also makes every accepted sigil attributable, which the
`(sigil, publisher)` leaf and fee attribution need. `BlockOutcome::publishers` reports the
attribution per block; the sigil log records it per sigil.

The wire encoding (`encode_bundle`, protocol format) is hand-rolled rather
than bincode, since every node must agree on it byte for byte. Each anchor is
written once per group of sigils sharing it. `Bundle::signed` sorts the sigils
by anchor, then nullifier, and `decode_bundle` admits only that unique
encoding — entries strictly increasing by (anchor count, nullifier), groups of 1 to
255, an anchor starting a second group only after a full one — so the
publisher's order is also the block tree's leaf order and the order the
aggregate is verified in. For `n` sigils and `g` groups the bundle takes
`128 + 9g + 112n` bytes, saving `32(n−1)` bytes versus the full-signature
bundle. A single sigil's aggregate is its own response (the first BIP 458
coefficient is one), so a bundle of one sigil is checked as the ordinary
BIP340 signature `nonce ‖ response`.

Two things keep publications of different versions apart. A node scans only
transactions whose txid starts with its **marker prefix**, so a network that
takes a new marker with a new DA format never sees the earlier format's
publications. The L1-sequenced demo network does this: it uses `5c07` for
half-aggregated bundles, after "5c05" (a full signature per sigil), "5c04"
(an anchor per sigil), "5c03" (a stored Schnorr challenge) and "5c02" (the
SHA-256-hashed v2). A network that keeps its marker across consensus
versions reads earlier versions' batches when it replays, and ingest
rejects them: a validator's block signature is over the network identity,
which includes the consensus version. Staging, validator-sequenced, avoids
even that on a reset: a reset starts a new network under a marker no staging
network has had (`deploy/staging/fresh-network.py`) and a scan start height
just below the chain's tip, so it reads none of the batches of the networks
before it.

On Bitcoin a bundle travels in one of two **carriers**
(`crates/node/src/da/{annex,envelope}.rs`), chosen per node by `da_publish`:

- `annex` (the default): the input-0 Taproot annex of one key-path spend,
  `0x50 ‖ 0x00 ‖ bundle`. Mutinynet relays it; Bitcoin Core does not relay a
  transaction with an annex.
- `witness`: a commit-reveal pair. The commit pays to a Taproot output whose
  only leaf is the envelope `<key> OP_CHECKSIG OP_FALSE OP_IF "shielded_csv" <bundle>
  OP_ENDIF`, the bundle split into pushes of at most 520 bytes (none when
  empty), with the DA funding key as both `<key>` and internal key. The reveal
  spends it by script path, so the leaf script in its input-0 witness carries
  the bundle. The publisher broadcasts both at once, the reveal spending the
  unconfirmed commit output; the commit holds only the reveal's fee and a dust
  output and returns the rest as change, so a reveal that never relays strands
  only that output.

Either way the transaction carrying the bundle — the annex transaction, or the
reveal — is the one whose `nSequence` is ground to the marker, and the one the
DA handle (`AnnexId`, named for the first carrier) and the publication index
name. A scanner reads input 0 of every marker transaction: the annex if it has
the framing above, else the leaf script if it is exactly the envelope (any
32-byte key). It extracts the same bundle bytes from either, and everything
after — the order of bundles within a block, ingest, the publication index — is
unchanged by which carrier brought them. A node reads both carriers whatever it
publishes in.

Reading the witness carrier is an ingest rule, so adding it bumped
`CONSENSUS_VERSION` from 1 to 2 (`crates/core/src/parameters.rs`) without
changing the marker: the bundle encoding and the annex framing were unchanged,
and every annex publication was just as valid under version 2. A version-1
node and a version-2 node scanning the same marker diverge from the first
block in which the pinned publisher's bundle reaches the chain only in a
reveal, or in a reveal earlier than in an annex — which anyone can arrange by
copying a signed bundle into an envelope. The version makes that divergence
refused rather than silent ([consensus](consensus.md#consensus-version)): a
node refuses a data directory written under another version (exit 65), wallets
refuse a validator root, proof or publisher on another version, and nodes
relay no signature across versions. The protocol has no users yet, so a
re-sync was the whole migration. Where a re-synced node starts scanning
depends on its configuration. With a `scan_start_height` it replays from that
height. With none, a fresh L1-sequenced node, or a fresh validator-sequenced
node that publishes, starts at the DA tip, and the ledger history it built
under the earlier version is not rebuilt. There are two exceptions under
validator sequencing. A fresh follower (a node without the publisher) refuses
to start with `scan_start_height` unset. That check is only for a missing
value: the node cannot tell whether a configured height is early enough, so
the operator has to verify that it is at or before the first batch. A follower
whose origin is after the batch carrying block 1 starts and keeps scanning,
but its ledger stays at genesis, and once it sees a later batch it reports
that it is waiting for block 1 (block 2 when a genesis deposit occupies
block 1). A
validator publisher whose ledger is rebuilt around its retained signed-block
log has a checkpoint and no scan cursor, so it scans from DA height 0 and its
services wait until the scan reaches the tip; the node warns of this at
startup.

Consensus version 17 binds the configured uniqueness window in the account,
prepared-sigil and coin proof statements. It changes the proof and handoff
encodings. Wallet keyfiles and backups took format 31 with it, and bridge
stores format 2 (now 3, which also keeps a settled pending coin's completed
proof). Earlier files are refused. The version changes the network identity
and genesis root. L2 block and signature encodings and the ledger sidecar
layout (format 23) remain the same, and nodes require a fresh version-17 history.

Consensus version 20 makes a coin's recipient the address binding
`b = H(0x14 ‖ identity ‖ blind)` alone; `H(0x04 ‖ Q ‖ b)` only names the
courier mailbox, and the receive relation takes no key. Wallet keyfiles and
backups use format 34. Nodes require a fresh version-20 history.

Consensus version 18 replaces the hash function (see [Hashing](#hashing)). It
changes every hash, root, signature and network identity. Wallet keyfiles and
backups use format 32. No encoding changes, and nodes require a fresh
version-18 history.

Consensus version 16 changed bundle verification, inclusion leaves, and
publication proof fields. Wallet keyfile format 29 introduced the compact
publication proofs, and format 30 stored the complete account proof statement
in the wallet record. Historical v15 publications and pending wallet state
belong to the earlier network. The L1-sequenced demo scans under a new
marker and sees none of the earlier publications. A consensus version
change also changes staging's network identity, which an ordinary staging
deploy refuses; an explicit reset (`reset_staging_network`) starts the new
network under a fresh marker and a scan start height just below the chain's
tip, so it too sees none of the earlier publications.

Consensus version 19 introduces deployment-bound requests and sealed detached
handoffs. The new consensus version derives a new network identity and genesis
while retaining version 17's DA, Merkle and proof encodings. Use a fresh
history and wallets, drain pending activity on the earlier demo deployment, and
reissue requests and contact cards. Version 19 used keyfile format 33. Version 20 uses keyfile format 34. Version 21 removes the finalised count from the account commitment and uses keyfile format 35 (and 36). Version 22 removes the Lightning withdrawal opening and uses keyfile format 42. Version 23 moves every proven object onto MORPS's layouts: one tagged hash in two families, fixed-depth 4-ary trees (the history, the window of depth 15, the sigil tree, the account's pending, finalisations and received trees), ledgers as `(root, N)` pairs, the account's keys, ledger and coins records, coin IDs `H_SEND(seed)`, Sends of sixteen slots, and the account and prepare proofs. It changes every hash, root, proof and handoff encoding, and uses keyfile format 43, ledger sidecar format 24, bridge store format 5 and publisher index format 10. Wallet format 44 adds payer-approved Lightning fee caps, and format 45 tips to X handles, neither changing consensus. Keyfile format 46, under the same consensus version, keeps with each withdrawal the address and key of the bridge it was made for. Start a fresh network history and wallet for version 23. Version 24 keys the window, the sigil log and every lookup by nullifier digest, adds the genesis deposit in block 1 and ReceiveDeposit, and uses keyfile format 47, ledger sidecar format 25, bridge store format 6 and publisher index format 11; the network identity hashes the network nonce. Start a fresh network history and wallet for version 24.



The wallet's full **sigil** represents an **account-state transition**
(`crates/core/src/claim/sigil/mod.rs`).
It carries the **nullifier** of the state it spends —
the old ephemeral x-only pubkey `P` — a **commitment to the account state being
finalised** `cm(Σ)` (the spec's `ξ = (P, cm(Σ), anchor, sig)`), an
**anchor**, the leaf count `n` of the account's anchor (which is also its
ledger state when it signs), and a BIP340 Schnorr signature by `P` over
`H(0x06 ‖ cm(Σ) ‖ StateRoot::of(anchor) ‖ t)`, the anchor's signed root,
which the sigil does not carry: a verifier reads it from its own history at
`n`. The standalone sigil is `P ‖ cm(Σ) ‖ n_le64 ‖ sig ‖ t`, 152 bytes
(`Sigil::canonical_bytes`). The commitment is to Σ — the state `P`
belongs to, with the outgoing coins already in its pending tree — *not* the
successor: it is what the ratchet opens against the finalised state.
`Wallet::finalise` therefore commits the state it signs; the keys rotate at the
ratchet. Publishing it atomically nullifies the old state (by exposing `P`) and
finalises it; the publisher bundles sigils onto the DA layer and consensus
tracks their nullifiers. A sigil's nullifier is therefore *always* an x-only
pubkey on the wire, in the publication index and over the vRPC. Proven objects
hold its digest instead, `nf = H(0x29 ‖ P)` (`Nullifier`, from `P` by its
`From<PublicKey>`), and name a
sigil without its signature by the sigil digest
`ξd = H_XI(nf ‖ cm(Σ) ‖ anchor.root ‖ anchor.n)` (`sigil_digest`), the anchor
as the ledger pair ingest reads at `n` in its own history. The anchor is
checked at ingest for **freshness** — `n` must be the count of one of the last
`A` roots of this ledger's own history. Fork recovery and account rollback are not implemented.

**Coins are not posted to DA.** A coin is the value object that moves between
accounts: a Send has sixteen slots, the payments in the first and fillers
(amount 0, recipient zero, a seed derived like a payment's) in the rest
(`AccountState::send`, `AccountRecord::coins_for`). `create_outgoing_coin`
makes one Send of one payment; `pay` packs its recipients sixteen to a Send
(`Wallet::send_all`). Neither signs anything — any number of Sends
accumulate in the pending tree until `publish` signs the one sigil that
finalises them together; while a publication awaits `ratchet`, every
transition on the account — a new coin, `publish`, `receive`, an exclusion —
is refused, since the sigil commits to the state as it stands. It returns a
`CoinCode { identifier, recipient, amount }` (the identifier is the coin's
seed) for the sender to use with `deliver`. Before `publish` signs the sigil,
the wallet catches its account up with Exclude, so that its anchor is its
ledger state, and runs the spec's **Prepare** with `f = false`
(`AccountProver::prepare` with `PrepareWitness::Sigil`,
`crates/core/src/relations/prepare.rs`). The prepare proof decides the account
proof, opens its commitment and states `prep = H_PREP(ξd ‖ R ‖ N)` over the
pending tree `(R, N)`; the wallet keeps the resulting
`Prepared { statement, uniqueness_window: B, proof }`, whose statement holds the
digest's preimage. Every coin a sender hands over is a `SentCoin`
(`crates/core/src/relations/coin.rs`): a prepare proof, the coin, its opening in
the pending tree the proof states, and for a prepared sigil its publication.

- A **pending coin** (`PendingCoin`): the coin with no publication yet, the
  signed sigil and the publisher's receipt. The sender hands it over as soon as
  the receipt is held, before the sigil lands, and can go offline. The payee
  verifies it against the configured window, checks that the prepare proof
  names the sigil (`PendingCoin::verify`), and checks the receipt under the
  network's receipt key. Once the sigil lands, the payee completes it
  (`PendingCoin::complete`) with the publication proof, the ledger `ℓ_pub` it
  names and the prefix proof from the sigil's anchor to it.
- A **coin** (`SentCoin`) complete: either with that publication, or with a
  prepare proof of `f = true` (`PrepareWitness::Finalised`), which states one
  of the sender's finalisations, `fin = H_FIN(R ‖ ℓ_pub ‖ N)`, and needs no
  publication because the sender's Ratchet already checked it. The sender makes
  the second on demand from its current account for any coin it ever finalised
  (`Wallet::coin_proof`); it keeps no proof of an earlier state.
  `SentCoin::check` is the one check of a coin: decide the prepare proof, open
  the coin below `N` under `R`, and for a prepared sigil run the publication
  check (the sigil's leaf opens at `ξd` in a block that is the newest of
  `ℓ_pub`, `ℓ_pub` extends the anchor, `1 ≤ n − t ≤ B`). It returns the coin's
  time, `ℓ_pub`. It is hash-only beside the decision; no prover runs to make a
  coin.

Both use a tagged bincode `CoinHandoff` payload (`Coin` or `Pending`).
The wallet encrypts it for the recipient in courier messages and in
[detached handoffs](spec.md#courier-messages). Here `R` and `N` are the root
and count of the pending tree: the coins sent since the last finalisation,
fillers included, so `N` is a multiple of 16 and the batch's size, not a
lifetime count. Every coin one sigil finalises shares `R`, `N` and the time, so
payees can tell they were paid together; a filler's seed is derived like a
payment's, so no path shows which siblings are fillers. One prepare proof serves
every coin it finalises. A Ratchet empties the pending tree, so two
finalisations of one account share no leaf, and their roots and paths do not
link them.

The rest of the sender's state stays out of the handoff, including its anchor
before it caught up. The receiver checks the time is a root the pinned validator
attested, or one such a root extends (`SentCoin::anchor_is_attested` over an
`AttestedRoot`, a check made outside the relations), and places the coin's time
in its own history, in whichever order the two lie (`Wallet::receive_proof`,
the incoming-coin relation's `Chain`, hash-only). Nothing less than a checked
coin credits it: a pending coin is kept, not credited, and the bare `CoinCode`
a `create-coin` prints is the sender's own handle for `deliver`, carrying no
time and no proof, and a receiver refuses it. A coin's validity/uniqueness
lives in the account's client-side PCD (stubbed here), not in a DA publication.

The coin names its **payee**, and the receiver checks that against its own
identity (`BalanceError::WrongRecipient`) rather than asserting it — a receiver
that stamped itself in would make any leaked code claimable by whoever holds it.
The check is the spec's Receive constraint ("verify recipient: Address belongs
to current account") as an **identity-equality opening**: `coin.recipient` must
equal `H_ADDRESS(identity ‖ blind)` for the identity pinned in the state *being
credited*, with only the blind free (a witness, hashed). Knowing another
account's identity digest and blinds therefore does not let you credit a coin
addressed to them — knowledge is not the credential, the account being mutated
is. (`Wallet::receive` finds the blind by scanning its issued indices.)
Receiving the *same* coin twice stays a separate check, unaffected by which
address was used.

A coin's **seed** is the sender's to choose and makes the coin unique; no
relation checks it ([spec](spec.md#coin) explains it and its cost). The wallet
derives it as `H(0x22 ‖ account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)`
(`claim::coin::coin_seed`), with `account_state_hash =
H(0x21 ‖ identity ‖ balance_le ‖ nf_cur)` of the state before the Send
(`AccountRecord::hash`) and `index` the coin's position in the pending tree, so
an honest sender never repeats one. The coin's **ID** is the proven record
`H_SEND(seed)` (`Coin::id`). The account's coin trees are committed by `cm(σ)`
through its coins record. A coin has one leaf form, protocol format: its
**outgoing leaf** `H_OUT_COIN(seed ‖ recipient ‖ amount)` (`Coin::outgoing_leaf`),
immutable and untimed, which the sender's pending tree holds and a coin opens.
`received_coins` (the spec's `receivedCoins`) is an indexed tree
(`ReceivedCoins`, depth 12) of coin IDs in arrival order: it holds no value and
no time, only the ID. The pending tree (`PendingCoins`, depth 6) holds the coins
sent since the last finalisation; `finalisations` (`Finalisations`, depth 12)
holds one leaf a Ratchet, `H_FIN(R ‖ ℓ_pub ‖ N)`, the pending tree it finalised
and the ledger its sigil was published in. A ratchet appends that leaf and
empties the pending tree; it touches no coin leaf. The committed record holds
**no coins**: `AccountRecord::received` is the indexed tree's root and next
index, and `AccountRecord::{pending, finalisations}` the two append trees
reduced to their frontiers (the path of the first free position: the root in
the form that admits an append). The coins live in the `AccountState` that owns
the record (`AccountState::{received_coins, sent_coins, finalisations}`,
persisted in the keyfile beside the record; `sent_coins` holds every coin sent,
fillers included, batch by batch), with the trees over them kept built: never
serialised, built once when the state is opened (`AccountState::new`, which
refuses lists that do not reproduce the record's roots, so `Wallet::build`
refuses such a keyfile), and advanced with each transition. A send appends
through the frontier the record holds (`Frontier::append`); a
receive takes the ID's insertion proof, the gap leaf that holds it and the path
of the next free position, and recomputes the root with the ID inserted
(`ReceivedCoins::root_after_insert`), so the relation moves the root from the
same proof that showed the coin unreceived. An opening of a finalised batch's
coin rebuilds that batch's tree on demand (`AccountState::sent_opening`).
A coin's *time* is established by its check, not the leaf: the ledger the
finalising sigil was published in (`SentCoin::check`, `SentCoin::time`). A coin
lies in one pending tree, so it has one time, whichever prepare proof shows
it. A coin is the same coin by its ID: the incoming-coin relation takes an
insertion proof of `H_SEND(seed)` under the received root
(`AccountState::received_absence`), so a repeated ID is refused whatever time
it is presented with, and anyone who knows a coin's seed before it is received
could make it unreceivable by paying the same recipient that seed first. What a
receiver credits is the coin the handoff carries (`SentCoin::coin`), opened by
a path (`SentCoin::opening`) against the pending root the prepare proof states,
below its count — so the terms credited, and the fact of finalisation, are
bound to the state the published sigil committed to rather than to the
sender's word.

The abstract `Claim`/`Resource`/`State` model in `crates/core/src/lib.rs` (the seam in
`crates/core/src/state`) frames *both* as "claims" — **coins** (serial number = coin id, unique
relative to the receiving account) and **accounts** (serial number = pubkey, unique
relative to the ledger) — but that is the theory the seam is shaped for; concretely
only account-transition sigils reach the DA layer.

Validity is a client-side PCD proof; on the ledger side, validity is just the
validator's signature over the state root.

## Publisher receipts

When the permissioned publisher accepts a sigil, it answers with a receipt: a
BIP340 signature by the publisher key over

```
H(0x07 ‖ publisher ‖ nullifier ‖ cm(σ) ‖ n_le64 ‖ sig ‖ t)   // 1 + 32 + 152 bytes
```

the publisher's x-only key and the sigil in its `canonical_bytes` form
(`receipt_message`, `verify_receipt` in `claim::sigil`; **protocol format**,
pinned in its tests). `0x07` sits next to the `0x02`–`0x06` labels. The
receipt promises the sigil will be ingested, which the publisher can keep
because it controls every condition ingest applies (see the publisher in
[architecture](architecture.md)); the key inside the preimage keeps a receipt
from being lifted onto another publisher. The sender hands the receipt to each
payee inside its pending coin, so the payee holds the same promise, and checks
it under the same key.

The preimage names no network, and does not need to. The sigil inside it is
signed over the ledger root at its anchor's count, and every root commits to
its network's genesis leaf, which commits the
[network identity](consensus.md#network-identity): two networks share no
root, so a sigil verifies on one network only, and a receipt for it promises
an ingestion only there. Where two deployments share a publisher key (the default demo key, which
the example config, `scripts/demo.sh` and the deployed demo node all use), a
receipt signed on one still verifies as a signature on the other, but it is
for a sigil the other ledger refuses as stale, so it promises nothing there.

Under validator sequencing the validator signs the receipt instead
(`ValidatorKey::receipt`, same message with the validator's key in place of the
publisher's), and wallets check it against the validator key they pin for
roots. The validator signs a root as `H(0x2d ‖ network ‖ root)` and a receipt
as `H(0x07 ‖ …)`: the tags differ, so neither signature can pass for the
other short of a hash collision.

## Batches

Under validator sequencing the validator posts its ledger blocks to the DA
layer in batches (`crates/core/src/ledger/batch.rs`; **protocol format**):

```
batch = first_ordinal u64 ‖ response 32 ‖ (len u32 ‖ group+ ‖ root 32 ‖ validator_sig 64)+
```

Integers are little-endian. A block's body is only its sigils, in the
[anchor groups](#what-a-client-posts) of an L1 bundle (`group+`), under the
same uniqueness rules and limits, with `len` its byte length. It carries no
publisher key, no publisher signature and no aggregate response. Under
validator sequencing the publisher is the validator: there is no second
signer, so a block holds no key or signature of its own beside the
validator's. Block `i` has ordinal `first_ordinal + i`, which is also its
height under this mode. `root` is the ledger root right after the block, and
`validator_sig` is the validator's signature over the block as a whole, the
only signature over it:

```
H(0x13 ‖ network ‖ ordinal_le64 ‖ body_digest ‖ root)   // 1 + 32 + 8 + 32 + 32 bytes
body_digest = H(0x2e ‖ group+)
```

(`block_body_digest` in `claim::sigil` and `crates/core/src/validator.rs`;
**protocol format**, both pinned in their tests), where `network` is the
[network identity](consensus.md#network-identity) and `body_digest` hashes the
block's anchor groups exactly as the batch carries them, each anchor as its
count: the root after the block, which the message signs, fixes the history
the counts are read in, and a node checks the signature on a block ahead of
its ledger, before it has the roots at those counts. The message needs no
publisher field: under validator sequencing the network identity covers the
validator key, in both its publisher and its sequencer slot, so a signature
made for one network names its publisher too. The signature verifies only
under the network identity the validator signed, even when the same key signs
for multiple networks. The body digest's tag `0x2e` keeps it apart from an L1
bundle's signing message (`0x26`), which hashes the same groups after a
publisher key and a response.
Everything signed is in the batch, so a node verifies the signature as it
reads a block, before it has the blocks ahead of it, and a copy of a block
under another ordinal fails there
([consensus](consensus.md#sequencing-modes)). That the root is the one the
block produces is checked when the block is applied. The root costs 32 bytes
a block. Without it the signature could not be checked until then, and the
ordinal would be unauthenticated for exactly the blocks that have to wait.
A block's sigils are in publication order (anchor count, then nullifier), since
the group encoding requires it. The encoding is unique: at least one block,
each body in its unique form, nothing trailing.

The ledger leaves, the stored sigil records and the inclusion proofs of a
validator-sequenced network keep their formats: their publisher field holds
the validator's service ID, which the ledger attributes every sigil to.

`response` is the one BIP 458 aggregate of every sigil's signature in the
batch, taken over the blocks in order and each block's sigils in publication
order; that sequence is the order the randomizers run in. A batch of exactly
one sigil is checked as that sigil's BIP340 signature `nonce ‖ response`.
The validator sequences and signs blocks at the configured minimum interval
(`[validator] block_time_ms`). At flush time it gathers the unposted blocks
into batches. No signature made at sequencing time can cover an aggregate
formed at flush time, which is why a block's body has no response
and the batch has its own. Aggregating per batch rather than per block saves
32 bytes for every sigil after the first in the batch, rather than in each
block. The costs:

- A block's account signatures can be checked only together with every other
  sigil of its batch. Ingest verifies the aggregate once per batch, before it
  applies or defers any of its blocks. It is the costly check, two point
  multiplications a sigil, and anyone can post a batch, so every block's
  header is checked first (`Ledger::batch_verifies`): the aggregate is then
  computed only over sigils the pinned validator put in a block. A batch of
  blocks the ledger already holds is not checked, and nothing is taken from
  it. Verification needs nothing but the batch and the pinned keys, so a
  block deferred to wait for its predecessor is checked again when the replay
  re-reads its payload.
- A batch is authenticated whole or not at all. One invalid response, or one
  block the pinned validator did not sign, fails the batch: none of its
  sigils count and none of its blocks is applied or deferred, even blocks
  that are valid in themselves. Ingest and the publication index apply the
  same rule. A copy of valid blocks in a batch that fails carries nothing,
  and leaves the batch that carries them correctly unaffected.
- Only authentication is all-or-nothing. Once a batch passes it, its blocks
  are applied one at a time, in order, each as it would be alone: a block
  the ledger already holds is skipped, one ahead of the ledger is deferred,
  and the next one is applied if the rules accept its sigils and it produces
  the root the validator signed. A block that fails there is rejected by
  itself. The blocks before it in the batch stay applied; nothing is rolled
  back.
- The aggregate does not tie blocks to one batch. BIP 458 lets an aggregate
  be extended with further full signatures, and a new one be formed from
  full signatures alone. A batch of exactly one sigil shows that sigil's
  full signature (`nonce ‖ response`), so the DA layer by itself is enough to
  append such a batch's block to the batch before it, or to join a run of
  them. Beyond that, the validator's node serves every block with its full
  signatures at `/block/{ordinal}`, from which anyone can form a valid batch
  of any consecutive run of the validator's blocks. None of this gains
  anything over reposting a batch verbatim: each block's validator signature
  still binds its sigils, its ordinal and its root, whichever batch carries
  it.

The validator's log keeps each block with its full signatures
(`L2Block`, node-local); a node recovering from that log checks every
signature individually before applying a block (`Ledger::apply_block`), since
no batch aggregate vouches for a logged block.

For a batch of `k` blocks holding `n` sigils in `g` anchor groups in all, the
payload takes `40 + 1,673k + 9g + 112n` bytes (`BATCH_OVERHEAD`,
`CARRIED_BLOCK_OVERHEAD`): per block its length, root and validator signature.

## Payment requests

What a payee hands a payer (`shielded_csv_wallet::request`), modelled on Taproot
Assets addresses: a bech32m string whose human-readable part names the
chain family — `scsv` (mainnet), `tscsv` (Mutinynet and other test networks),
`rscsv` (a local, in-memory ledger) — and whose data is a TLV stream, each
record `type ‖ length ‖ value` with type and length in Lightning's BigSize
(1 byte below `0xfd`, else a marker and 2, 4 or 8 bytes big-endian):

| Type | Field | Value |
|---|---|---|
| 0 | version | `u8`, required, `1` |
| 2 | address | 64 bytes, required: the mailbox opening `Q ‖ b` of the payee's address, `Q` x-only; the payer pays `b`, and posts the handoff to the mailbox `H(0x04 ‖ Q ‖ b)` |
| 3 | courier | UTF-8 URL, `https` or, for a loopback host only, `http`, with no userinfo, query or fragment: where the payer delivers the coin handoff |
| 5 | amount | `u64` big-endian, at most `MAX_MONEY`; absent means the payer chooses |
| 7 | memo | UTF-8 |
| 8 | nonce | 16 random bytes, required: tells otherwise equal requests apart |
| 9 | card | empty: the request is a contact card, which names no amount or memo |
| 10 | signature | 64 bytes, required: BIP340 by `Q` over the request hash |
| 12 | deployment | 32 bytes, required: the deployment's full `NetworkId` |
| 15 | identity | 32 bytes: the payee's account identity, which opts the request in to [note-derived coins](#note-derived-addresses) |

Types appear in strictly increasing order, once each; an unknown even type is
refused and an unknown odd type skipped, so later versions can add optional
fields. An amount above `MAX_MONEY` is refused when read and never signed
(`PaymentRequest::decode`, `PaymentRequest::signed`): no coin can pay it.
The cap also keeps every amount a wallet accepts within the JS number a front
end reads it as, exact to 2^53 - 1, well above `MAX_MONEY`; an amount past
2^53 - 1 would fail every list that holds it. Every request has one encoding,
up to letter case — non-minimal BigSize, out-of-order or repeated types,
trailing bytes, and bech32 padding that is not zero or runs to a whole
character are refused; all-uppercase reads as the same request, as bech32
allows for QR codes — and may run to
bech32m's 1023 characters (no 90-character limit, as in BOLT 11). Links carry it as
`scsv:<request>`, or `web+scsv:<request>`, the only form a browser lets a site
register a handler for, and a payer reads either prefix. The web app's copied
and shared links and QR codes are `https://<site>/#pay=<request>` instead,
which a first-time visitor or a camera app can open, and whose request, after
the `#`, never reaches the site's server; the web app reads that form and the
`?pay=<request>` one earlier versions handed out, the CLI neither. The
wallet checks the signature, chain family and signed deployment ID before
debiting. Older version 0 requests and contact cards must be reissued. A bare
address lacks the key that signs the request and seals the handoff. Without a courier the payer hands over a
recipient-sealed file or text. A payee can also send a request to a contact, as an authenticated
courier message to the card the contact gave it, where the contact's wallet finds
it ([incoming requests](wallet.md#contacts-and-authenticated-messages)).

**Signed requests.** A request is signed by the key `Q` of the address it
pays, `IDSeed::mailbox_key(i) = H(0x15 ‖ seed ‖ i_le)`, with a BIP340
signature (without auxiliary randomness, so the same request signs the same)
over the **request hash**

```
H_req(len ‖ hrp ‖ records)
```

the BIP340 tagged SHA-256 hash with tag `scsv/request` (`shielded_csv_core::courier`),
of the network's human-readable part, length-prefixed (BigSize), and the bytes
of the records in order without the signature record (**protocol format**,
pinned in tests). The signed records include the full deployment ID.
Unknown odd records are signed and retained so the payer can re-encode the
request to the signed bytes. A request whose signature does not verify is
refused when read (`PaymentRequest::decode`), and the hash also names the
request (`PaymentRequest::request_hash`). The signature shows that the holder of
the request's mailbox key `Q` made it with exactly these fields, and names no
sender. It does not show who owns the paid address `b`: anyone can pair `b`
with a key of their own and sign a valid request whose handoff goes to their
mailbox, so a payer trusts a request for who sent it, not for its signature. A wallet signs requests for its own issued addresses only
(`Wallet::signed_request`); a contact card is such a request for any amount,
marked by the signed type 9 record (`Wallet::signed_card`). Only a marked
request is taken as a card: an any-amount request with no memo names no more
than a card, and without the mark a payer could add it as a contact whose
introductions the payee never reads (a wallet takes introductions on its public
card only). The record is odd, so a wallet that does not know it still pays a
card as a request.
Editing a request's terms signs it again under a fresh nonce
(`WalletService::resign`), with every other term it carries: courier, amount,
memo, the card mark, the identity and any record the wallet does not know. Every request the
wallet signs goes through one helper (`Wallet::sign_request`), so a card whose
courier is changed stays a card, and a term added later is carried too.

A typed request must use the dedicated fields for the courier, amount,
memo, card mark and identity. The wallet rejects those types in the extension records before
debiting so the payment uses the signed terms.

A request names no handle. A wallet's name key for an X account at a names
service, `H(0x19 ‖ seed ‖ account_utf8)` (`IDSeed::name_key`; `account` the
account's numeric id as the service names it, 1 to 32 ASCII digits, after the
fixed-length seed; one key per account, apart from every mailbox key, so two
accounts linked to one wallet show the service and their senders no key in
common), signs each request the wallet uploads for that account, beside the
request's own mailbox key. A **bundle** is the request's text, a `.` and the
name key's BIP340 signature, hex, over
`H(0x18 ‖ network ‖ "shielded-csv-names/1 bundle " ‖ request)`
(`shielded_csv_core::names`, `shielded_csv_wallet::names::sign_bundle`; **protocol format**,
pinned in tests), and a payer checks a bundle against the name key the lookup
returned. The wallet's calls to the service are signed over the same hash of
the call's statement. `network` is the signing wallet's network identity, so a
signature made on one network verifies on no other
([names and tips](wallet.md#names-and-tips)); no request signature uses the
tag.

### Note-derived addresses

A payer may send a **note** with a coin, at most 2048 bytes and opaque to the
wallet, sealed with the coin in every courier handoff of it
(`Recipient::note`, `CourierMessage::NotedHandoff`). A request carrying the
type 15 record binds the two: a coin paid to it with a note pays not the
request's address `b` but the address that exact note derives under the
identity the record names (`PaymentRequest::address_for`,
`Address::of_note`; pinned in tests):

```
note blind = H(0x16 ‖ note)                      // an unproven string, its length taken too
recipient  = H_ADDRESS(identity ‖ note blind)    // Address::open(identity, note blind)
```

The coin, its seed and the receive relation are unchanged: the relation
checks `recipient = H_ADDRESS(identity ‖ blind)` for the blind the payee
supplies, which here is the note blind instead of a seed-derived
`H(0x03 ‖ seed ‖ i_le)`. The two labels keep a note blind from ever being an
address blind, so a note never names an issued address. The handoff still
goes to the request's mailbox `H(0x04 ‖ Q ‖ b)`. Without the record, or
without a note, the coin pays `b` as any other. The record is odd, so a
wallet that does not know it pays the request at `b`; it is signed with the
rest, so it cannot be added, changed or dropped without the payee's key.
What a payee accepts, and what publishing its identity reveals, is in
[wallet](wallet.md#notes-with-coins).

## Account backups

A wallet's encrypted backup at a courier ([wallet](wallet.md#backup-and-restore))
uses two more labels, both unproven hashes of the seed alone
(`IDSeed::{backup_key, backup_cipher_key}`; pinned in tests), and one courier
hash over the upload (`shielded_csv_core::backup`; a test checks that the signature
binds each field, with no fixed vector for the hash):

```
backup key        = H(0x08 ‖ seed)                          // its x-only key names the backup
backup cipher key = H(0x09 ‖ seed)
upload message    = H_bak(len ‖ origin ‖ d_old ‖ d_new)     // signed BIP340 by the backup key
```

`H_bak` is the BIP340 tagged SHA-256 hash with tag `scsv/backup`
(`shielded_csv_core::courier`), like `H_req` above and not a protocol preimage.
It covers the courier's origin, length-prefixed (BigSize), then `d_old`, the
SHA-256 of the backup the upload replaces, and `d_new`, the SHA-256 of the
new backup. `d_old` is 32 zero bytes whenever the courier holds no backup
for the key: on the first upload and again once a held backup has expired.
The origin is the RFC 6454 one (`scheme://host[:port]`), without any path
prefix, so it keeps a signed upload from being replayed at a courier on
another origin; couriers served under different path prefixes of one origin
are not told apart. `d_old` keeps an upload from being replayed over a newer backup, but
not onto a courier that has let the backup expire, where the first upload
and those after it replay in order. Tag `0x0a`, which an earlier upload
message used, is retired and never reused.

The stored backup is a 24-byte nonce and the XChaCha20-Poly1305 ciphertext,
with the key as associated data, of the bincode `{ format, account }`: the
keyfile format and the keyfile's account record, without the seed or its
entropy. No node or relation reads any of it.

## Faucet claim tokens

One more tag hashes the seed alone (`IDSeed::faucet_token_key`; pinned in a
test): the secret a wallet's [faucet claim tokens](wallet.md#faucet) derive
their nonces and blinds from. No node or relation reads it.

```
faucet token key = H(0x11 ‖ seed)
```

## Withdrawals

A withdrawal ([wallet](wallet.md#withdrawals), [spec](spec.md#withdrawal-flow))
uses separate destination tags (`shielded_csv_core::claim::withdrawal`; pinned in tests):

```
withdrawal commitment = H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)   // the coin's recipient field
withdrawal key        = H(0x0f ‖ seed ‖ recipient ‖ amount_le)         // 1 + 32 + 32 + 8 bytes
acknowledgement       = H(0x10 ‖ bridge ‖ key)                         // 1 + 32 + 32 bytes, signed BIP340
```

The commitment is a hiding, binding commitment to a raw `scriptPubKey`
(at most 10 000 bytes, length-prefixed) under a fresh 32-byte salt, in a
domain apart from addresses. Tag `0x12` was the Lightning withdrawal
commitment until consensus version 22 removed it; it is retired and never
reused. Lightning is paid through the Lightning payout service instead, as an ordinary
payment to its wallet ([wallet](wallet.md#lightning-payments)): no Lightning
invoice is committed to on the ledger, and the BOLT11 parsing both sides use
(`shielded_csv_core::lightning`) is no protocol format.

The key hashes
the same fields as the coin's outgoing leaf under its own label: a function of
the leaf alone, it names one coin however it is handed over, and links
the payout that carries it to nothing on the ledger. The acknowledgement is
the bridge's BIP340 signature (no auxiliary randomness) over its own x-only
key and the withdrawal key.

A **claim** is `WithdrawalClaim { handoff: CoinHandoff, opening }`, where
`opening` is `Onchain { script, salt }` (bincode variant 0, the only one; the
enum keeps the encoding claims have had since version 12). Its bincode form is hex on the
command line, and the bridge's answers are
JSON ([API](../API.md#bridge)). The wallet's seed binds the sender state,
pending index, recipient and amount, so its independent debits to the same
commitment and amount have distinct withdrawal keys.

Consensus version 12 added the typed opening and a Lightning hash domain;
version 22 removed the Lightning variant and its domain. Across both the
onchain commitment, withdrawal key and acknowledgement preimages and the
onchain opening's encoding are unchanged. All services and wallets must agree
on the consensus version, and older node directories are refused and
re-synced. `Send`, account relations and sigil ingestion rules are unchanged:
the recipient remains an opaque commitment.

## Bincode values

Everything not hand-rolled above (proof responses, transactions, handoffs,
claims, courier messages, keyfiles, backups and the node's block log and
sidecar) is serde bincode in its standard configuration: little-endian,
variable-length integers, a `u64` length before each string, byte buffer,
sequence and map. `shielded_csv_core::wire` is the one decoder for it at run time
(encoders call bincode directly or through `wire::encode`; the bytes are the
same). `decode_exact` takes one value and refuses trailing bytes;
`decode_prefix` takes one value off the front (the block log, a format
number).

The decoder checks the declared length of a string or byte buffer against
the bytes that remain before allocating anything for it, so a length the
input does not back fails the decode. Bincode's own serde decoder allocates
the declared length up front, so nine bytes declaring a 2^50-byte string
abort the process; that is why no code calls it directly. Sequences and maps
were never sized that way: serde builds them an element at a time, and the
capacity it reserves up front from a declared length is capped at 1 MiB per
collection. None of this limits how large a received value may be; that is
for each transport to cap before decoding. The check does not change the
encoding: the decoder accepts exactly the bytes bincode accepts and yields
the same values.

## Hashing

- **One hash function everywhere** — `hash(tag, parts)` in
  `crates/core/src/hash.rs`: FIPS 202 SHA3-256 (Keccak-f[1600], rate 1088
  bits, capacity 512) of a payload in the MORPS proof system's fresh-sponge
  format ([MORPS](morps.md#2-hash)), the one its prover arithmetizes, under a tag whose type says the
  family. A 136-byte rate block holds 128 payload bytes (lanes 0–15) and an
  8-byte side channel (lane 16) that no payload byte reaches:
  - payload byte `i` is byte `i mod 128` of block `⌊i / 128⌋`;
  - block 0's side channel is the family's byte and seven zero bytes, and a
    payload under 128 bytes is zero-filled to 128, so that byte is always rate
    byte 128;
  - every later block's side channel is zero;
  - the last block is closed by FIPS 202's padding: `0x06` after the
    side-channel byte in a one-block message, after the payload's last byte
    otherwise, and `0x80` at rate byte 135.

  So a digest is stock SHA3-256 of the blocks' bytes before the padding, and a
  payload of `n` bytes costs `max(1, ⌈n / 128⌉)` permutations. The format is
  consensus format, pinned in tests against digests computed independently
  with Python's `hashlib`. (BIP340 signatures and the BIP 458 randomizer hash
  with SHA-256 internally — that is part of the signature scheme, not of these
  preimages. The courier's tagged hashes, Lightning payment hashes and the
  faucet's tokens are SHA-256 as their own formats fix, and are not protocol
  preimages.)
- **Two families**, kept apart by the side-channel byte, so the same 128
  payload bytes hash differently in each:
  - **Proven** (`Kind`, side channel `0x14`, the proof system's application
    domain): what a proof opens. The payload is exactly 128 bytes, one permutation. A
    **record** lays its fields out from byte 0, zeros after them, and the kind
    word `"SCSV" ‖ 0^3 ‖ kind` at bytes 120–127; a **tree node** (`node`) is
    the payload of its four 32-byte children, with no kind word, which is
    sound because no position is opened both as a node and as a record
    ([MORPS](morps.md#2-hash)). The record layouts and kinds are the spec's
    [table](spec.md#hashes) and `crate::hash::kind`, whose byte values are the
    proof system's.
  - **Unproven** (`Label` and `Untagged`, side channel `0x17`, the
    never-proven application domain): every digest no proof opens, of the payload
    `len(data) as u64 LE ‖ data`. The length keeps a short payload apart from
    the same one followed by zeros. A protocol string's `data` opens with its
    own one-byte `Label` from the registry below, written `H(0x.. ‖ …)` in
    these documents.
- **Every protocol string hashed opens with a label of its own.** Two
  preimages of one length are then different hashes whatever their contents.
  The registry is `crates/core/src/resource/id.rs` (`tag`). Values `0x01` to
  `0x16` are the account-side ones, given where each is described: the key and
  address derivations, a sigil's signing message, receipts, the backup keys,
  withdrawals, the faucet token key and the note blind (`0x16`, [note-derived
  addresses](#note-derived-addresses)). That range also holds `0x13`, the
  message a validator's block signature is over (`validator.rs`). Retired
  values are never reused: `0x01` (the account ID, now `H_ID`), `0x0a`, `0x0b`
  and `0x0c` (the backup upload message, the per-seed contact key and the
  request message, moved to the courier's tagged hashes and per-address keys),
  `0x0d` (the history's root, now `H_LEDGER`), `0x12` (the Lightning
  withdrawal commitment, removed in consensus version 22) and `0x14` (the
  address binding, now `H_ADDRESS`). `0x17` through `0x1a` label escrow secrets, names signatures, name keys and payout hints. `0x1b` to `0x1f` are unassigned. The ledger-side labels
  start at `0x20`:

  | Label | Preimage after the label | Function |
  |---|---|---|
  | `0x21` | identity ‖ balance_le ‖ nf_cur | `AccountRecord::hash`, the base of the wallet's coin seeds |
  | `0x22` | account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le | `coin_seed`, the seed a wallet picks for a coin |
  | `0x26` | publisher ‖ aggregate_response ‖ (anchor ‖ count_u8 ‖ (nullifier ‖ cm(σ) ‖ nonce ‖ t){count})+ | `bundle_signing_message`, over the bundle's encoded anchor groups |
  | `0x29` | P | `H_nf`, a published key's nullifier digest `nf`, the gap tree's key in the window (`Nullifier`'s `From<PublicKey>`) |
  | `0x2c` | version_le32 ‖ A_le32 ‖ B_le32 ‖ sequencing ‖ len_le32 ‖ marker ‖ publisher ‖ sequencer (each `0x01 ‖ key`, or `0x00`; the sequencer is the pinned validator under validator sequencing only) ‖ nonce (32 bytes) | `NetworkId::derive`, the [network identity](consensus.md#network-identity) |
  | `0x2d` | network ‖ root | the message a validator's root signature is over (`validator.rs`) |
  | `0x2e` | (anchor ‖ count_u8 ‖ (nullifier ‖ cm(σ) ‖ nonce ‖ t){count})+ | `block_body_digest`, a validator-sequenced block's body: the `0x26` preimage without the publisher and the response |
  | `0x30` | txid ‖ vout_le32 | `deposit_coin_seed`, a deposit coin's seed `depSeed`, whose ID is `H_DEP(seed)` ([spec](spec.md#deposit-coin)); `txid` in Bitcoin's internal byte order. Reserved: the ledger extracts no deposits yet |

  Retired ledger-side labels, never reused: `0x20` (the account commitment,
  now `H_ACCOUNT`), `0x23` and `0x24` (the received and outgoing leaves; a
  received set holds coin IDs, and the outgoing leaf is `H_OUT_COIN`), `0x25`
  (a sigil's leaf, now `H_SIGIL`), `0x27` (a block's leaf, now `H_BLOCK`),
  `0x28`, `0x2a` and `0x2b` (the sparse Merkle tree's nodes, the MMR's leaves
  and the bound sigil root) and `0x2f` (the binary node merge). Tree nodes are
  proven (`node`).

  The withdrawal key (`0x0f`) hashes the same fields as the outgoing leaf
  (`H_OUT_COIN`) under an unproven label, so the families keep the two apart.
  A withdrawal commitment (`0x0e`, `0x12`) is unproven and an address a proven
  record, so no withdrawal commitment is an address short of a collision.
