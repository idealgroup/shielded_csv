# Protocol formats and payment objects

Read for bundle, sigil, coin, or hashing changes. See the local
[protocol specification](spec.md) and [implementation status](status.md).

## Vocabulary

The spec calls non-inclusion proofs **exclusion proofs**, inclusion proofs
**publication proofs**, and the old Finalise relation **Ratchet**. Ledger and
HTTP APIs retain `non_inclusion` / `inclusion`; relation and coin-proof types use
the spec's vocabulary. Keep these names at their existing boundaries until an
API change warrants a coordinated migration. The wallet SDK's `publish` signs
and submits the sigil; its `ratchet` applies the published transition and
rotates keys.

## What a client posts

The unit written to DA is a **bundle**: `Bundle { publisher, sigils, sig }`
(`claim::sigil`) — the sigils a publisher collected, annotated with its x-only
identity and BIP340-signed over a fixed canonical preimage
(`bundle_signing_message`, protocol format: `0x26 ‖ publisher ‖ count_le ‖ sigil…`, each
sigil in its 160-byte `canonical_bytes` form, including the anchor). Ingest verifies
the signature under the key the bundle *names* and rejects the whole payload if it
fails, exactly like an undecodable one. In the permissioned iteration ingest also
**pins the publisher**: every node is configured with the one publisher key whose
bundles count (`LedgerConfig::publisher`, `[publisher] pubkey`), and a validly
signed bundle under any other key is rejected whole. The DA layer is open, so
anyone can write a bundle; pinning keeps everyone else's bundles from landing
sigils or advancing the ledger, which the publisher relies on to promise
inclusion. That protection holds only while the pinned key is private. A publishing
node whose `[publisher] secret` (and `GLASS_PUBLISHER_SECRET`) is unset signs with a fixed demo key that anyone with
the repository has; it warns at startup, but it pins that key, so such a node is **not
actually permissioned** — anyone can sign a bundle it accepts. The shipped
`deploy/glass_coins.toml` sets no secret and has this property until one is provisioned
(the deploy job writes `GLASS_PUBLISHER_SECRET` to the node's environment file when the repository has that
secret, and `pubkey` must then be changed to match).
The signature also makes every accepted sigil attributable, which the
`(sigil, publisher)` leaf and fee attribution need. `BlockOutcome::publishers` reports the
attribution per block; the sigil log records it per sigil. On the wire
(`encode_bundle`, protocol format, hand-rolled rather than bincode since every
node must agree on it byte for byte) each anchor is written once per group of
sigils sharing it: `publisher ‖ sig ‖ (anchor ‖ count_u8 ‖ (nullifier ‖ cm(σ) ‖
sig){count})+`. `Bundle::signed` sorts the sigils by anchor, then nullifier, and
`decode_bundle` admits only that unique encoding — strictly increasing sigils,
groups of 1 to 255, an anchor starting a second group only after a full one —
so the publisher's order is also the block tree's leaf order. The DA format is
versioned by the txid **marker prefix** (`marker = "5c05"` = bundle v5, anchors
grouped; "5c04" carried an anchor per sigil, "5c03" a stored Schnorr challenge,
"5c02" was the SHA-256-hashed v2), so scanners of
different versions never see each other's publications.

On Bitcoin a bundle travels in one of two **carriers**
(`crates/node/src/da/{annex,envelope}.rs`), chosen per node by `da_publish`:

- `annex` (the default): the input-0 Taproot annex of one key-path spend,
  `0x50 ‖ 0x00 ‖ bundle`. Mutinynet relays it; Bitcoin Core does not relay a
  transaction with an annex.
- `witness`: a commit-reveal pair. The commit pays to a Taproot output whose
  only leaf is the envelope `<key> OP_CHECKSIG OP_FALSE OP_IF "glass" <bundle>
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

Reading the witness carrier is an ingest-rule change, so it bumped
`CONSENSUS_VERSION` from 1 to 2 (`crates/core/src/parameters.rs`); the marker
stays "5c05", since the bundle encoding and the annex framing are unchanged
and every annex publication is just as valid under version 2. A version-1 node
and a version-2 node scanning the same marker diverge from the first block in
which the pinned publisher's bundle reaches the chain only in a reveal, or in a
reveal earlier than in an annex — which anyone can arrange by copying a signed
bundle into an envelope. The version makes that divergence refused rather than
silent ([consensus](consensus.md#consensus-version)): a node refuses a data
directory written under version 1 (exit 65), wallets refuse a validator root,
proof or publisher on the other version, and nodes relay no signature across
it. The protocol has no users yet, so a re-sync is the whole migration; a
re-synced node starts scanning at the DA tip, as every fresh node does, so the
ledger history it built under version 1 is not rebuilt.

The payload inside a bundle is a **sigil**: an **account-state transition**
(`crates/core/src/claim/sigil/mod.rs`). It carries the **nullifier** of the state it spends —
the old ephemeral x-only pubkey `P` — a **commitment to the account state being
finalised** `cm(Σ)` (the spec's `ξ = (Σ.pubkey, cm(Σ), sig, anchor)`), an
**anchor** (the signer's most recent `StateRoot::digest()`), and a BIP340 Schnorr
signature by `P` over `H(0x06 ‖ cm(Σ) ‖ anchor)`. The commitment is to Σ — the
state `P` belongs to, with the outgoing coin already in its `sentCoins` — *not*
the successor: it is what `check_advance` opens against the finalised state.
`Wallet::finalise` therefore
commits the state it signs; the keys rotate at the ratchet. Publishing it atomically
nullifies the old state (by exposing `P`) and finalises it; the publisher
bundles sigils onto the DA layer and consensus tracks their nullifiers. A sigil's
nullifier is therefore *always* an x-only pubkey. The anchor is checked at
ingest for **freshness** — it must name one of the last `A` roots of this
ledger's own history. Fork recovery and account rollback are not implemented.

**Coins are not posted to DA.** A coin is the value object that moves between
accounts: `create_outgoing_coin` emits one (the spec's outgoing-coin
transition, signing nothing — any number accumulate on the current state
until `publish` signs the one sigil that publishes them together; while a
publication awaits `ratchet`, every transition on the account — a new coin,
`publish`, `receive`, updating the ledger state — is refused, since the sigil
commits to the state as it stands). It returns a
`CoinCode { identifier, recipient, amount, nullifier }` for the sender to use
with `deliver` once the sigil is published. `publish` does not just sign the
sigil: it proves the spec's **PrepareSigil** over it (`prepare_sigil`,
`crates/core/src/relations/prepare_sigil.rs`) — the state it commits to is
valid, the key it exposes is unpublished from the account anchor through the
root `ℓ_t` the exclusion range ends at — and keeps the statement, a
`PreparedSigil { sigil, end: ℓ_t, end_ordinal: t, sent_root: R, sent_count: N,
proof }`. Two handoffs build on it (`crates/core/src/relations/coin.rs`):

- A **pending coin** (`PendingCoin`): the prepared sigil, the untimed outgoing
  coin, its MMR opening and index under `R`, and the publisher's receipt. The
  sender hands it over as soon as the receipt is held, before the sigil
  lands, and can go offline. The payee checks it (`PendingCoin::verify`, and
  the receipt under the network's receipt key), keeps it, and once the sigil
  is published completes it (`PendingCoin::complete`) with the publication
  proof and the consistency proof from `ℓ_t` to the publication root.
- The **coin proof** (`CoinProof`): the untimed coin, its opening and index,
  `R`, `N` and the **publication root** `ℓ_pub`, which is the coin's time
  (`CoinProof::time`); `CoinProof::credited` produces the timed received coin.
  `CoinProof::prove` is the spec's account coin case: verify the prepared
  sigil, `verify_sigil` (the publication proof places the exact sigil under
  `ℓ_pub`, `ℓ_pub` extends `ℓ_t`, `1 ≤ n − t ≤ B`), and open the coin below
  `N`. Whoever holds the prepared sigil and the publication proof can prove
  it: the payee from its pending coin, or the sender after its own ratchet
  (`Wallet::coin_proof`, from the `Finalisation` the ratchet keeps). The two
  are the same proof; it never depends on the sender's ratchet.

Both go over the wire as a `CoinHandoff`, a tagged bincode enum (`Proof` or
`Pending`), so neither reads as the other, and as a hex string for a manual
handoff. Every coin one sigil finalises shares `R`, `N` and the time, so the
payees of one finalisation can see they were paid together. Payees of
different finalisations by one account can link those too: `N` is the
account's lifetime sent count, and a peak of the earlier accumulator stays a
node of the later one, so openings under the two roots can contain the same
MMR nodes. `R` and `N` are exposed so that one prepared sigil serves every
coin it finalises. The rest of the sender's state stays out of the handoff,
including its account anchor, the previous sigil's publication root. The receiver
checks the time is a root the pinned validator attested, or one such a root
extends (`CoinProof::anchor_is_attested` over an `AttestedRoot`, a check made
outside the relations), moves its own ledger state up to that root, and then
places the coin's time in its own history (`Wallet::receive_proof`, the
incoming-coin relation's tie, hash-only). Nothing less than a proof credits a
coin: a pending coin is kept, not credited, and the bare `CoinCode` a
`create-coin` prints is the sender's own handle for `deliver`, carrying no time
and no proof, and a receiver refuses it. A coin's validity/uniqueness lives in
the account's client-side PCD (stubbed here), not in a DA publication.

The code names its **payee**, and the receiver checks that against its own
identity (`BalanceError::WrongRecipient`) rather than asserting it — a receiver
that stamped itself in would make any leaked code claimable by whoever holds it.
The check is the spec's transition 4 ("verify recipient: Address belongs to current
account") as an **identity-equality opening**: `coin.recipient` must equal
`H(0x04 ‖ identity ‖ blind)` for the identity pinned in the state *being credited*, with
only the blind free. Knowing another account's identity digest and blinds therefore
does not let you credit a coin addressed to them — knowledge is not the credential,
the account being mutated is. (`Wallet::receive` finds the blind by scanning its
issued indices.) Receiving the *same* coin twice stays a separate check, unaffected
by which address was used.
The code itself is plaintext and unsigned, so an interceptor can rewrite fields;
what a rewrite cannot survive is the pair of bindings over it. The `identifier` is
`H(0x22 ‖ account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)`
(`claim::coin::coin_identifier`, protocol format) — a deliberate departure from
the spec's recipient-unique identifier with no prescribed derivation.
The account's two coin sets are **accumulators over coin leaves**,
and `cm(σ)` binds their roots (`AccountState::{received_root, sent_root}`)
and the **finalised index**, so the sigil signs a state's coins' terms onto
DA through them. A coin has two leaf forms, both protocol format: its
**outgoing leaf** `H(0x24 ‖ identifier ‖ payee ‖ amount)` (`Coin::outgoing_leaf`),
immutable and untimed, which the sender's accumulator holds and a coin proof
opens; and its **received leaf** `H(0x23 ‖ identifier ‖ payee ‖ amount ‖ anchor)`
(`Coin::received_leaf`), the coin as credited, time included, which the
receiver's accumulator holds. `received_coins` (the spec's `receivedCoins`) is a
sparse Merkle tree keyed by `key_of(identifier)` and holding each coin's
whole leaf (`SmtAccumulator::insert`, the primitive the window SMT's
`append` also goes through), so the root binds every received coin's terms
and time — what a fork rollback needs to find the credits that sat in the
rolled-back history. `sent_coins` is one append-only MMR over every coin the
account has ever sent, in order, and `finalised_index` is the watermark:
coins below it are finalised, and the rest are pending outgoing coins.
A ratchet moves the watermark to the end of the list and
touches no leaf, so a coin's leaf is fixed when it is sent (its `anchor`
field is the empty root in the sender's accumulator, always). The state
holds **no coins**: `AccountState::received` is the SMT root,
`AccountState::sent` the MMR reduced to its peaks (`MmrPeaks`, the root in
the form that admits an append), and the plaintext lists live in the wallet
(`Wallet::{received_coins, sent_coins}`, persisted in the keyfile) as the
witnesses. A send appends to the peaks with no witness at all; a receive
takes the coin's non-inclusion proof and recomputes the SMT root with the
leaf inserted (`SmtAccumulator::root_after_insert`), so the relation moves
the root from the same proof that showed the coin unreceived. `Wallet::build`
refuses a keyfile whose lists do not reproduce the state's roots.
A coin's *time* is supplied by the coin proof, not the leaf: the root the
finalising sigil's publication verified under, a root containing the
finalisation of every coin below the sent count the proof states
(`CoinProof::time`, `CoinProof::credited`). A coin re-proved under a later
sigil of the same account carries that later time, since sent leaves never
change; that makes a fork rollback conservative and never unsafe. A coin is the same coin by its `identifier`:
the incoming-coin relation takes a non-inclusion proof of
`key_of(identifier)` under the received root
(`AccountState::received_absence`), so a repeated identifier is refused
whatever payee or time it is presented with. Re-deriving the identifier needs
the sending account's state hash and the coin's index within it, which a
receiver never has; what a receiver credits is the coin the proof carries
(`CoinProof::coin`), as the sender recorded it, opened by an MMR path
(`CoinProof::opening` at `CoinProof::index`) against the sent root the
prepared sigil exposed, below its count (`CoinProof::sent_root`,
`CoinProof::sent_count`) — so the terms credited, and the fact of
finalisation, are bound to the state the published sigil committed to rather
than to the sender's word.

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
H(0x07 ‖ publisher ‖ nullifier ‖ cm(σ) ‖ anchor ‖ sig)   // 1 + 32 + 160 bytes
```

the publisher's x-only key and the sigil in its `canonical_bytes` form
(`receipt_message`, `verify_receipt` in `claim::sigil`; **protocol format**,
pinned in its tests). `0x07` sits next to the `0x01`–`0x06` preimage tags. The
receipt promises the sigil will be ingested, which the publisher can keep
because it controls every condition ingest applies (see the publisher in
[architecture](architecture.md)); the key inside the preimage keeps a receipt
from being lifted onto another publisher. The sender hands the receipt to each
payee inside its pending coin, so the payee holds the same promise, and checks
it under the same key.

The preimage binds no network. The protocol has no per-network identifier that
both publisher and wallet hold: the genesis root is a constant shared by every
ledger, the wallet's `Chain` is a coarse payment-request prefix the publisher
does not know (Mutinynet and any other test network are both `tscsv`), and the
validator key belongs to another role. Publisher keys therefore have to be
per-network, and where two deployments share one (the default demo key, which the example
config, `scripts/demo.sh` and the deployed demo node all use), a receipt for a sigil anchored at a root both
ledgers share, the genesis root at the least, verifies on both. A later anchor
names one ledger's history, since history leaves commit to its SMT and sigil
roots, and a genesis-anchored sigil is itself valid on both networks, so the
receipt adds no reach the sigil lacks. Pin a distinct publisher key per network;
adding a network identifier to the preimage would need a new protocol concept.

Under validator sequencing the validator signs the receipt instead
(`ValidatorKey::receipt`, same message with the validator's key in place of the
publisher's), and wallets check it against the validator key they pin for
roots. A nonempty MMR root is the `hash_bytes` of the 41-byte counted preimage
(tag, leaf count, bagged peaks), while a receipt is over the `hash_bytes` of
193 bytes, so neither can pass for the other short of a hash
collision.

## Batches

Under validator sequencing the validator posts its ledger blocks to the DA
layer in batches (`crates/core/src/ledger/batch.rs`; **protocol format**):

```
batch = first_ordinal u64 ‖ (len u32 ‖ bundle ‖ root 32 ‖ validator_sig 64)+
```

Integers are little-endian. Each block is carried as a bundle in its
[bundle encoding](#what-a-client-posts) (`encode_bundle`), anchor-grouped and signed by the publisher
exactly as under L1 sequencing, with `len` its byte length. Block `i` has
ordinal `first_ordinal + i`, which is also its height under this mode. `root`
is the ledger root right after the block, and `validator_sig` is the
validator's signature over the block as a whole:

```
H(0x13 ‖ version_le32 ‖ ordinal_le64 ‖ bundle_message ‖ root)   // 1 + 4 + 8 + 32 + 32 bytes
```

(`crates/core/src/validator.rs`; **protocol format**, pinned in its tests),
where `version` is the network's consensus version and `bundle_message` is
the digest the publisher signed the bundle over. The version is there
because a network is its consensus version: one restarted under a new
version keeps its keys, marker and scan start height, so the batches of the
network before it are in its scan range. Signed for another version, none of
their blocks verifies, and a fresh ledger cannot take up the old history.
Everything signed is in the batch, so a node verifies the signature as it
reads a block, before it has the blocks ahead of it, and a copy of a block
under another ordinal fails there
([consensus](consensus.md#sequencing-modes)). That the root is the one the
block produces is checked when the block is applied. The root costs 32 bytes
a block. Without it the signature could not be checked until then, and the
ordinal would be unauthenticated for exactly the blocks that have to wait.
A block's sigils are in publication order (anchor, then nullifier), since a
bundle requires it. The encoding is unique: at least one block, each bundle in its
unique form, nothing trailing.

## Payment requests

What a payee hands a payer (`glass_wallet::request`), modelled on Taproot
Assets addresses: a bech32m string whose human-readable part names the
network — `scsv` (mainnet), `tscsv` (Mutinynet and other test networks),
`rscsv` (a local, in-memory ledger) — and whose data is a TLV stream, each
record `type ‖ length ‖ value` with type and length in Lightning's BigSize
(1 byte below `0xfd`, else a marker and 2, 4 or 8 bytes big-endian):

| Type | Field | Value |
|---|---|---|
| 0 | version | `u8`, required, `0` |
| 2 | address | 32 bytes, required: the payee's diversified address |
| 3 | courier | UTF-8 `http(s)` URL with no userinfo or fragment: where the payer delivers the coin proof |
| 5 | amount | `u64` big-endian; absent means the payer chooses |
| 7 | memo | UTF-8 |
| 9 | key | 32 bytes, an x-only public key: on a contact card, its wallet's contact key; on a request sent to a contact, the key that signed it |
| 11 | signature | 64 bytes, BIP340 by `key` over the request without this record |

Types appear in strictly increasing order, once each; an unknown even type is
refused and an unknown odd type skipped, so later versions can add optional
fields. Every request has one encoding, up to letter case — non-minimal
BigSize, out-of-order or repeated types, trailing bytes, and bech32 padding
that is not zero or runs to a whole character are refused; all-uppercase
reads as the same request, as bech32 allows for QR codes — and may run to
bech32m's 1023 characters (no 90-character limit, as in BOLT 11). Links carry it as
`scsv:<request>`, or `web+scsv:<request>`, the only form a browser lets a site
register a handler for, and a payer reads either prefix. The web app's copied
and shared links and QR codes are `https://<site>/#pay=<request>` instead,
which a first-time visitor or a camera app can open, and whose request, after
the `#`, never reaches the site's server; the web app reads that form and the
`?pay=<request>` one earlier versions handed out, the CLI neither. A payer refuses a
request for another network, and also accepts a bare 64-hex address as a
request with no courier, amount or memo. Without a courier the payer hands
the coin proof over itself. A payee can also send a request to a contact: its
bech32m text is posted to the courier the contact's own request names, in
that request's address's mailbox, where the contact's wallet finds it
([incoming requests](wallet.md#requests-from-contacts)).

**Signed requests.** A wallet's contact key is `H(0x0b ‖ seed)` read as a
secp256k1 secret key (`IDSeed::contact_key`; tags `0x08`–`0x0a` are the
[account backup](#account-backups)'s keys and upload message). Its contact card — the request for
any amount it hands out with its name — carries the key's x-only public key
as `key`. A request it sends a contact carries the same `key` and a
BIP340 signature (without auxiliary randomness, so the same request signs the
same) over

```
H(0x0c ‖ s)
```

`s` being the request's bech32m text, lowercase, without the signature
record: the network's human-readable part and every other field, the key
included, in their one encoding (`glass_core::contact`,
`PaymentRequest::signed`; **protocol format**, pinned in tests). A payer
re-encodes the fields it read to check it (`PaymentRequest::signer`), so
unknown odd records are not covered, and a signature over a stream that
carried them does not verify. A valid signature only says the key's holder
made the request; whose key it is comes from the card the payer saved.
Both fields are odd, so a parser that predates them skips them and reads
the request they were added to; the encoding of a request without them is
unchanged.

## Account backups

A wallet's encrypted backup at a courier ([wallet](wallet.md#backup-and-restore))
uses three more tags, all hashed with `hash_bytes` from the seed alone or
over the upload (`IDSeed::{backup_key, backup_cipher_key}`,
`glass_core::backup`; pinned in tests):

```
backup key        = H(0x08 ‖ seed)                          // its x-only key names the backup
backup cipher key = H(0x09 ‖ seed)
upload message    = H(0x0a ‖ key ‖ previous ‖ H(backup))    // 1 + 3 × 32 bytes, signed BIP340
```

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
uses separate destination tags (`glass_core::claim::withdrawal`; pinned in tests):

```
withdrawal commitment = H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)   // the coin's recipient field
Lightning commitment  = H(0x12 ‖ len(invoice)_le16 ‖ invoice_utf8 ‖ salt)
withdrawal key        = H(0x0f ‖ identifier ‖ recipient ‖ amount_le)  // 1 + 32 + 32 + 8 bytes
acknowledgement       = H(0x10 ‖ bridge ‖ key)                         // 1 + 32 + 32 bytes, signed BIP340
```

The onchain commitment is a hiding, binding commitment to a raw `scriptPubKey`
(at most 10 000 bytes, length-prefixed). The Lightning commitment binds the
canonical lowercase signed BOLT11 invoice (at most 7 089 bytes,
UTF-8 with a two-byte little-endian length). Each uses a fresh 32-byte salt
and a domain apart from addresses and the other withdrawal rail. A Lightning
invoice specifies no amount, or exactly the coin's: the withdrawal coin's
positive satoshi value selects it and already binds it in the outgoing leaf
and withdrawal key. The millisatoshi conversion is checked for overflow
before spending. An invoice naming another amount, an invalid signature, or
malformed required fields is refused, and a claim whose coin's value differs
from its invoice's amount does not verify. Wallet and bridge admission additionally check expiry
against an explicit Unix timestamp and the configured Bitcoin network.
BOLT11 cannot distinguish custom signets such as Mutinynet, or testnet3 from
testnet4; the configured Lightning node and its routing enforce those chain
boundaries. Its returned payment preimage must hash with BOLT11's SHA256 to
the signed invoice's payment hash. That external Lightning check does not
replace any Glass commitment hash.

The key hashes
the same bytes as the coin's outgoing leaf under its own tag: a function of
the leaf alone, it names one coin however many sigils finalise it, and links
the payout that carries it to nothing on the ledger. The acknowledgement is
the bridge's BIP340 signature (no auxiliary randomness) over its own x-only
key and the withdrawal key.

A **claim** is `WithdrawalClaim { handoff: CoinHandoff, opening }`, where
`opening` is `Onchain { script, salt }` (bincode variant 0) or
`Lightning { invoice, salt }` (variant 1). Its bincode form is hex on the
command line, and the bridge's answers are
JSON ([API](../API.md#bridge)). The implementation's coin identifier already
binds the post-debit state, index, recipient and amount
([status](status.md)), so keying the bridge's paid set by the leaf rather
than by the identifier changes nothing here; it is the spec's choice, where
`coinTag` is the sender's.

Consensus version 12 adds the typed opening and Lightning hash domain. The
onchain commitment, withdrawal key and acknowledgement preimages are unchanged;
the opening's wire and persistence encoding changes even for onchain claims.
All services and wallets must agree on the consensus version (13 since
[validator batches](#batches) changed), and older node directories are refused
and re-synced. `Send`, account relations and sigil ingestion rules
are unchanged: the recipient remains an opaque commitment. Lightning payouts
still require the bridge's own ledger verification and L1 confirmation depth;
an invoice does not make a preconfirmation sufficient for an irreversible payout.

## Hashing

- **Hashing is MORPS Keccak everywhere** — `crates/core/src/hash.rs` (`hash_bytes` /
  `hash_pair`), a bit-exact port of the MORPS proof system's `morps-hash`:
  an overwrite-mode duplex sponge over Keccak-f[1600] (rate 1088 bits,
  capacity 512), **no `pad10*1`** — collision safety comes from domain tags
  and length framing instead. Every commitment,
  coin id, address, accumulator node, and BIP340 signing message goes through
  those two functions, which are **domain separated by a leading tag byte**
  from the MORPS domain registry: `hash_bytes` is `H(0x10 ‖ len_le ‖ data)`
  (morps `hash_leaf`) and `hash_pair` is `H(0x11 ‖ l ‖ r)` (morps
  `hash_node`), so a node merge can never collide with a byte-string hash.
  Both layouts are consensus format, pinned in tests against digests computed
  by morps-hash itself; the bit-compatibility is what lets the MORPS GKR
  prover prove these digests with no new domain entry. (BIP340 signatures
  still hash with SHA-256 internally — that is part of the signature scheme,
  not of these preimages.)
- **Non-empty MMR roots** use application tag `0x0d` (`tag::MMR_ROOT`):
  `hash_bytes(0x0d ‖ leaf_count_le ‖ bagged_peaks)`. The count is an 8-byte
  little-endian integer and the bagged-peaks digest is 32 bytes, making a
  41-byte preimage. Both the ledger-history and sent-coin MMRs use this form
  (`ledger/mmr.rs`); binding the count prevents a proof from relabelling a
  leaf's ordinal by claiming another MMR size. This changes every non-empty
  MMR root, including ledger genesis, and is identified by consensus version 3.
- **Every byte string hashed opens with a tag of its own.** `hash_bytes`
  separates a byte string from a node merge, not one byte string from
  another, so each protocol preimage starts with one byte from the registry
  in `crates/core/src/resource/id.rs` (`tag`). Two preimages of one length,
  such as a sparse Merkle tree base node and a sigil's signing message at 65
  bytes each, are then different hashes whatever their contents. Values
  `0x01` to `0x10` are the account-side derivations, receipts, backups,
  requests, the MMR root and withdrawals, given where each is described;
  the ledger-side ones are:

  | Tag | Preimage after the tag | Function |
  |---|---|---|
  | `0x20` | identity ‖ balance_le ‖ pubkey ‖ nullifier_pubkey ‖ ledger_state ‖ anchor ‖ received_root ‖ sent_root ‖ finalised_index_le ‖ blind_le | `AccountState::commit`, the commitment `cm(σ)` a sigil signs |
  | `0x21` | identity ‖ balance_le ‖ pubkey | `AccountState::hash`, the base of coin identifiers |
  | `0x22` | account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le | `coin_identifier` |
  | `0x23` | identifier ‖ recipient ‖ amount_le ‖ anchor | `Coin::received_leaf` |
  | `0x24` | identifier ‖ recipient ‖ amount_le | `Coin::outgoing_leaf` |
  | `0x25` | nullifier ‖ cm(σ) ‖ sig ‖ publisher | `inclusion_leaf`, a sigil's leaf in its block's tree |
  | `0x26` | publisher ‖ count_le32 ‖ sigil… | `bundle_signing_message` |
  | `0x27` | height_le32 ‖ smt_root ‖ sigil_root | `history_leaf` |
  | `0x28` | the bytes the tree writes | every digest of the sparse Merkle trees (`KeccakSmtHasher`) |
  | `0x29` | item | `key_of`, the sparse Merkle tree key of an item |
  | `0x2a` | item | an MMR leaf (`ledger/mmr.rs`) |
  | `0x2b` | leaf_count_le32 ‖ tree_root | a block's sigil root (`ledger/block_tree.rs`) |

  The withdrawal key (`0x0f`) hashes the same fields as the outgoing leaf
  (`0x24`); the tags keep the two apart. None of the untagged forms these
  replace was known to collide with another; the tags remove the reliance on
  lengths happening to differ.
