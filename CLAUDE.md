# glass_coins

A demo of the **Glass Coins** protocol: a privacy ledger whose state lives
in the Taproot **annex** of Bitcoin transactions (the DA layer), not in a separate
chain. Spec: https://hackmd.io/H7BO61ART0CazAh752K2eQ (the protocol spec — the
camera-ready "Glass Coins"/sheaf document lives at this URL now) and
https://hackmd.io/0m_lNUfnTju2dciJCg9ZUA (the older working design notes). The
protocol spec has renamed non-inclusion proofs to **exclusion proofs** and
inclusion proofs to **publication proofs** (and the Finalise relation to
**Ratchet**); the ledger/service query surface keeps the older names
(`non_inclusion`/`inclusion`), while the coin proof (`CoinProof`), which the
spec defines in the new vocabulary, uses the spec's. A codebase-wide rename to
the spec's terms is deferred — pure churn across APIs, endpoints, and docs
with no behavioural gain.

## Layout

A Cargo workspace, `crates/*`:

- `glass-core` — the protocol: hashing, IDs/keys/addresses, account state,
  sigils, coins, relations, the consensus ledger (accumulators, persistence),
  the vRPC/archive proof services and their `*Response` types. No async, no
  network; builds for `wasm32-unknown-unknown`. Test fixtures in
  `glass_core::testing` behind the `testing` feature.
- `glass-wallet` — `Wallet`, the HTTP clients (publisher, vRPC, archive), and
  `WalletService`: the payment flows over a platform-supplied `Transport` and
  `Storage`, returning values rather than printing. Builds for wasm32 too;
  this is what the CLI, web and iOS wallets drive.
- `glass-node` — DA layer, publisher, the axum servers, config, `glass node`.
- `glass-cli` — the `glass` binary (`glass wallet` lives here) and the e2e
  tests.
- `glass-wallet-wasm` — wasm-bindgen bindings (`GlassWallet`) over
  `WalletService` for the browser; `scripts/build-wasm.sh` builds the
  package the web app loads. Empty on native targets.

The ledger sits in core rather than node because the relation checkers'
tests need a real ledger to produce proofs against, and a dev-dependency
cycle would compile core twice with incompatible types.

## What a client posts

The unit written to DA is a **bundle**: `Bundle { publisher, sigils, sig }`
(`claim::sigil`) — the sigils a publisher collected, annotated with its x-only
identity and BIP340-signed over a fixed canonical preimage
(`bundle_signing_message`, protocol format: `publisher ‖ count_le ‖ sigil…`, each
sigil in its 192-byte `canonical_bytes` form, including the anchor and the
signature's BIP340 challenge). Ingest verifies
the signature under the key the bundle *names* and rejects the whole payload if it
fails, exactly like an undecodable one. There is deliberately **no allowlist** —
the DA layer is open, so consensus cannot stop foreign publications; what the
signature buys is that every accepted sigil has a cryptographically attributable
submitter, which is what the `(sigil, publisher)` leaf, fee attribution, and future
preconfirmation accountability need. `BlockOutcome::publishers` reports the
attribution per block; the sigil log records it per sigil. The DA format is
versioned by the txid **marker prefix** (`marker = "5c03"` = bundle v3, the
Keccak-hashed protocol; "5c02" was the SHA-256-hashed v2), so scanners of
different versions never see each other's publications.

The payload inside a bundle is a **sigil**: an **account-state transition**
(`crates/core/src/claim/sigil/mod.rs`). It carries the **nullifier** of the state it spends —
the old ephemeral x-only pubkey `P` — a **commitment to the account state being
finalised** `cm(Σ)` (the spec's `ξ = (Σ.pubkey, cm(Σ), sig, anchor)`), an
**anchor** (the signer's most recent `StateRoot::digest()`), and a BIP340 Schnorr
signature by `P` over `H(0x07 ‖ cm(Σ) ‖ anchor)`, carrying its BIP340 challenge `e`,
which ingest recomputes and checks (the leaf commits `e`, and the Initialise
relation reads it as a witness). The commitment is to Σ — the state `P`
belongs to, with the outgoing coin already in its `sentCoins` — *not* the
successor: it is what `check_advance` opens against the finalised state, and what
the `k + e·x = s` challenge `H(P, R, cm(Σ))` hashes. `Wallet::finalise` therefore
commits the state it signs; the keys rotate at the ratchet. Publishing it atomically
nullifies the old state (by exposing `P`) and finalises it; the publisher
bundles sigils onto the DA layer and consensus tracks their nullifiers. A sigil's
nullifier is therefore *always* an x-only pubkey. The anchor is checked at
ingest for **freshness** — it must name one of the last `A` roots of this
ledger's own history — but not for fork-consistency, which needs fork handling
the demo does not have.

**Coins are not posted to DA.** A coin is the value object that moves between
accounts: `send` emits one (the spec's outgoing-coin transition, signing
nothing — any number accumulate on the current state until `finalise` signs
the one sigil that publishes them together; while a publication awaits
`ratchet`, every transition on the account — `send`, `finalise`, `receive`,
advancing the ledger state — is refused, since the sigil commits to the state
as it stands), it is transmitted off-chain to the recipient as a
`CoinCode { identifier, recipient, amount, nullifier }`, and `receive` credits it
after checking the sender's sigil landed. The full handoff is the spec's **coin
proof** (`CoinProof`, `src/relations/coin.rs`): the finalised coin itself —
its `anchor` set to the root the sender was finalised in by the ratchet that
finalised it — and the sender's `AccountValidityProof`, whose **anchor** is
the sender's *current* one, the same root or a later one, chained to the
coin's by an MMR consistency proof the proof carries. The receiver checks the
account's anchor is a root the pinned validator signed, or one its current
signed root extends (`AccountValidityProof::anchor_is_attested`, a signature
check made outside the relations), moves its own ledger state up to that
root, and then places the coin's time in its own history
(`Wallet::receive_proof`, the incoming-coin relation's tie, hash-only).
Nothing less than the sender's proof credits a coin: the bare `CoinCode` a
`send` prints is the sender's own handle for `coin-proof`, carrying no time
and no proof, and a receiver refuses it. A coin's validity/uniqueness lives in
the account's client-side PCD (stubbed here), not in a DA publication.

The code names its **payee**, and the receiver checks that against its own
identity (`BalanceError::WrongRecipient`) rather than asserting it — a receiver
that stamped itself in would make any leaked code claimable by whoever holds it.
The check is the spec's transition 4 ("verify recipient: Address belongs to current
account") as an **identity-equality opening**: `coin.recipient` must equal
`H(identity ‖ blind)` for the identity pinned in the state *being credited*, with
only the blind free. Knowing another account's identity digest and blinds therefore
does not let you credit a coin addressed to them — knowledge is not the credential,
the account being mutated is. (`Wallet::receive` finds the blind by scanning its
issued indices.) Receiving the *same* coin twice stays a separate check, unaffected
by which address was used.
The code itself is plaintext and unsigned, so an interceptor can rewrite fields;
what a rewrite cannot survive is the pair of bindings over it. The `identifier` is
`H(account_state_hash ‖ index_be64 ‖ recipient ‖ amount_le)`
(`claim::coin::coin_identifier`, protocol format) — a deliberate departure from
the spec's "coinID is a random string whose construction the circuit need not
check". The account's two coin sets are **accumulators over coin leaves**,
and `cm(σ)` binds their roots (`AccountState::{received_root, sent_root}`)
and the **finalised index**, so the sigil signs a state's coins' terms onto
DA through them. A coin has two leaf forms, both protocol format: its
**outgoing leaf** `H(identifier ‖ payee ‖ amount)` (`Coin::outgoing_leaf`),
immutable and untimed, which the sender's accumulator holds and a coin proof
opens; and its **received leaf** `H(identifier ‖ payee ‖ amount ‖ anchor)`
(`Coin::received_leaf`), the coin as credited, time included, which the
receiver's accumulator holds. `received_coins` (the spec's `incomingCoinAccumulator`) is a
sparse Merkle tree keyed by `key_of(identifier)` and holding each coin's
whole leaf (`SmtAccumulator::insert`, the primitive the window SMT's
`append` also goes through), so the root binds every received coin's terms
and time — what a fork rollback needs to find the credits that sat in the
rolled-back history. `sent_coins` is one append-only MMR over every coin the
account has ever sent, in order, and `finalised_index` is the watermark:
coins below it are the spec's `finalisedOutgoingCoins`, the rest its
`outgoingCoins`. A ratchet moves the watermark to the end of the list and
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
A coin's *time* is supplied by the coin proof, not the leaf: the sender's
current anchor, a root containing the finalisation of every coin below its
finalised index (`CoinProof::time`, `CoinProof::credited`). It may be later
than the root the coin actually landed under, which makes a fork rollback
conservative and never unsafe. A coin is the same coin by its `identifier`:
the incoming-coin relation takes a non-inclusion proof of
`key_of(identifier)` under the received root
(`AccountState::received_absence`), so a repeated identifier is refused
whatever payee or time it is presented with. Re-deriving the identifier needs
the sending account's state hash and the coin's index within it, which a
receiver never has; what a receiver credits is the coin the proof carries
(`CoinProof::coin`), as the sender recorded it, opened by an MMR path
(`CoinProof::opening` at `CoinProof::index`) against the sender's sent root,
below the sender's finalised index — both public inputs of the validity
proof — so the terms credited, and the fact of finalisation, are bound to the
attested state rather than to the sender's word.

The abstract `Claim`/`Resource`/`State` model in `crates/core/src/lib.rs` (the seam in
`crates/core/src/state`) frames *both* as "claims" — **coins** (serial number = coin id, unique
relative to the receiving account) and **accounts** (serial number = pubkey, unique
relative to the ledger) — but that is the theory the seam is shaped for; concretely
only account-transition sigils reach the DA layer.

Validity is a client-side PCD proof; on the ledger side, validity is just the
validator's signature over the state root.

## Consensus state (one accumulator, block-structured)

Maintained per DA block; the demo lives in `crates/core/src/ledger`. Only **nullifier-bearing**
blocks advance the window. `StateRoot(Digest)` (`ledger/mod.rs`) is what the
validator signs — the **history MMR** root, and nothing else.

The history MMR holds one leaf per nullifier-bearing block:

```
history_leaf = H(height ‖ smt_root ‖ sigil_root)
```

so it transitively commits to every accepted sigil *and* every historical window
root. Being append-only, any older root is provably an ancestor of a newer one by
an MMR consistency proof — which is what lets an account advance the accumulator
it is bound to, and why the whole signed root (not one hand-picked field of it)
can be the value an ID binds.

Three structures hang off that one root:

1. **Per-block sigil tree** (`ledger/block_tree.rs`) — a binary Merkle tree over
   the block's accepted sigils, its root in that block's history leaf. The leaf is
   the spec's `(sigil, publisher)` tuple:
   `H(nullifier ‖ cm(σ) ‖ sig ‖ e ‖ publisher)`, where `e` is the signature's
   BIP340 challenge — one flat tagged `hash_bytes`
   (`claim::sigil::inclusion_leaf`) over fixed-width components. The tree is `merkle_cbt`'s complete binary tree — its shape is
   fixed by the leaf count, with no duplicated trailing node — and
   `hash_bytes`/`hash_pair` tag separation rules out leaf/inner-node ambiguity.
   Answers "was this ever accepted?" → **finality**.
2. **Non-inclusion SMT** — sorted, merklized set of the nullifiers in the last
   `window_blocks` (**B**), its post-block root in that block's history leaf.
   Answers "is this unspent right now?" → **uniqueness** within the window.
3. **History MMR** itself — authenticates both of the above at a specific block
   **ordinal**, so old proofs check against the current signed root.

An inclusion proof is therefore two levels (`vrpc::InclusionResponse`, the one
inclusion proof type, which the `Claim` seam also names): a
path from the sigil's leaf to its block's `sigil_root`, then the block's
`BlockCommitment` — height, ordinal, both roots, and an MMR path bound at that
ordinal via `MmrAccumulator::verify_inclusion_at`. It attests *which transition*
landed, *who submitted it*, and *in which block* — the last of which is what the
account-chain PCD needs and a flat all-sigils MMR cannot express.

A current-window non-inclusion proof is just a tip-anchored historical one, so
both share the `HistoricalNonInclusion` type. Every history MMR starts with a
**genesis leaf** at ordinal 0 (`ledger::genesis_leaf`: height 0, the empty
SMT root, the empty sigil root — a synthetic block with no sigils), so every
root, the very first included, has a newest leaf to anchor a proof at.
`StateRoot::genesis()` is that first root, a protocol constant every node
computes identically; the all-zero `StateRoot::empty()` is never a ledger root
and survives only as the "untimed" sentinel on a coin that has not been
finalised.

Node shapes differ along exactly one axis, which `ledger/state.rs` makes
type-level. Every `Ledger` owns the same `WindowState` (the SMT and the history
MMR), so **all shapes sign identical roots**. The `SigilStore` parameter decides
only whether a node can *serve* sigil inclusion proofs: `Pruned` keeps no sigil
records; `Archival` keeps the block-structured **sigil log**
(`ledger/sigil_log.rs`, fixed-width records plus block boundaries so per-block
trees are rebuildable) and so gains `Ledger::prove_nullifier_inclusion`. Asking a
pruned ledger for an inclusion proof is a compile error, not a runtime `None`.
The two shapes' on-disk checkpoints are not interchangeable; the sidecar carries
a format version and `Ledger::open` refuses a directory written by another shape
or an incompatible version.

### System parameters and the two windows

`A` and `B` are protocol constants in `src/parameters.rs`, identical for every
service and every wallet.

- **A** — anchor freshness. `Ledger::ingest_block` rejects a sigil whose
  `anchor` is not one of the last A roots of its own history.
- **B = `window_blocks`** — the uniqueness window. A nullifier is admitted
  into nullifier-bearing block `n` only if it is in none of blocks
  `(n − B, n]`, so one published in block `j` is spendable again in block
  `j + B`: ingest checks a candidate block against the SMT minus the block
  that would leave the window with it (`Ledger::nullifier_is_spent`, which
  the publisher applies ahead of time), and expires that block before
  applying the new one. A config `window` overrides `B` only to stand up a
  separate network (tests, devnets).
- **B' = `retention_blocks` ≥ B** — how far back a server will *serve* historical
  proofs. Retention does **not** change the root; it only bounds reach.

The relations bound the gap between an exclusion range's end and the block a
sigil lands in by `B`: within `B` blocks the window still covers the gap, so
consensus itself rules out a publication there. A sigil that lands later than
that is not stuck — its prover fetches a range reaching further, ending at
any root within `B` of the landing block and chained to the anchor the claim
names (`/non-inclusion-range/{nullifier}/{anchor}/{end}`) — so `A` and `B`
need no relation to each other for provability. There is no rangeless case:
an account bound to the genesis root ranges from the genesis leaf, like any
other account from its anchor's newest leaf.

## Services (one binary, `glass node`; `src/cli/node.rs`)

`glass node` runs one shared `Ledger<S>`, one DA scan loop, one committer. Config sections
toggle roles (`[publisher] enable = true`, `[vrpc]`, `[archive]`), bitcoin.conf
style. The ledger takes the most capable shape any enabled role needs:

- **Publisher** (`src/publisher`) — accepts client transactions, enforces uniqueness
  and anchor freshness (a sigil no block would take is refused at submit),
  bundles sigils to DA, and commits scanned blocks into its ledger view. Rejects a
  uniqueness proof whose SMT root isn't among the last B. It holds a `PublisherKey`
  — its **protocol identity**, which signs the bundles it publishes — but **no
  root-signing key**: the `ValidatorKey` that attests roots for clients lives on the
  vRPC/archive, and `glass node` mints one of those and shares it across the enabled
  serving services. Three distinct keys are in play: the DA *funding* key (`secret`,
  signs the Bitcoin tx — pure plumbing), the publisher identity
  (`[publisher] secret`), and the validator's root-signing key
  (`validator_secret`).
- **vRPC** (`crates/core/src/vrpc`, HTTP in `crates/node/src/vrpc.rs`) — signs the state root and serves non-inclusion / inclusion /
  range / consistency proofs. `Vrpc` = `Pruned` (window queries only);
  `FullVrpc` = `Archival`.
- **Archive** (`crates/core/src/archive`, HTTP in `crates/node/src/archive.rs`) — `Ledger<Archival>` with unbounded retention; keeps
  all sigils and serves full-history inclusion + historical/range non-inclusion.
  `ArchiveApi`.

HTTP endpoints for all three services are listed in `API.md`.

Config: one `glass_coins.toml`, CLI > file > default, `deny_unknown_fields`. See
`config/glass_coins.example.toml` and `config/mutinynet.toml`.
`config/mutinynet.toml` references a **test-only** key that must only ever be funded
on Mutinynet.

## Client root-update

A stateless client anchors to a signed root. To use a newer root it advances its
anchor with an MMR **consistency proof** (old root is an ancestor of the new one),
served by any node over any gap. Each flow also fetches the proof it needs — a
`finalise` lifetime range for its next nullifier, whose last tile is the
current window's non-inclusion, a `receive`/`ratchet` inclusion of the
sender's spend — sourced vRPC within B', archive beyond. Wallet: `src/wallet`,
`src/cli/wallet.rs` (`advance_anchor`, `fetch_consistency`, `Wallet::try_advance_anchor`).

## Account ID, addresses, and keys

Everything account-side hangs off the spec's **ID** — `(randomSeed,
ledgerAccumulator)` — fixed once at `Wallet::generate` and never moved. Four
preimages derive from it, domain-separated by a leading tag byte and all
**protocol format** (`crates/core/src/resource/id.rs`, documented side by side there):

| quantity | preimage | role |
|---|---|---|
| identity | `H(0x01 ‖ seed ‖ accumulator)` | what addresses commit to |
| genesis key | `H(0x02 ‖ seed ‖ accumulator)` | nullifies the first transition |
| address blind | `H(0x03 ‖ seed ‖ i_le)` | per-index, so blinds are re-derivable |
| address | `H(0x04 ‖ identity ‖ blind_i)` | a diversified address |
| key-schedule master | `H(0x06 ‖ seed ‖ accumulator)` | BIP32 master of the keys after genesis |
| sigil message | `H(0x07 ‖ cm(σ) ‖ anchor)` | what a sigil's signature is over |

(`0x05` tags the re-hash step of the digest→scalar mapping.) Ephemeral keys
after genesis are the BIP32 children at `index + 1` of that master
(`IDSeed::ephemeral_privkey`), so the whole key schedule — and with it all three
keys a state carries — reconstructs from `(seed, accumulator, index)`, and one
seed bound at two accumulators has two disjoint schedules rather than one
shared past the genesis key. The tags matter: identity, genesis key and
key-schedule master all hash the *same two inputs*, and nothing else keeps
them apart.

**Only the genesis transition commits a signing nonce**; every later state has
`nullifier_nonce = None`. The spec's
*Initialise* relation constrains `x = H(id)` and then `k + e·x = s (mod r)`,
`e = h(P, R, cm(σ))`: the account's genesis key arrives as a *scalar* and the
thing published on-chain is a *point*, and that equation is how the two are
tied together without elliptic-curve arithmetic in the circuit. It binds only
because `k` was committed before `e` could be known — with `k` free the prover
would set `k = s − e·x` and the relation would hold for any key. *Ratchet*
deliberately has **no** such check: from the first transition on, keys move
forward as points (`σ_{i+1}.pubkey = Σ_i.nullifier`), anchored at that one
scalar-to-point link, and the signature itself is verified publicly by
consensus (`Ledger` ingest) rather than in-circuit. So `Wallet::finalise` uses the
committed nonce at index 0 and BIP340's own message-derived nonce afterwards,
where it cannot repeat across two different states. No later state carries a
nonce at all: a committed value nothing ever matches would only mislead the
circuit that eventually reads it.

**The genesis nonce is drawn once, at `Wallet::generate`**, and the genesis
state commits to it from birth. It has to: an account can receive coins before
it ever spends, so `genesis` requires the nonce present the moment the state
exists rather than materialising at signing time. It is kept as
`Wallet::genesis_nonce` — the one piece of key material the seed cannot
reproduce, and the witness the Initialise proof opens — and `rotate_keys` puts
it back into the state at index 0, so a keyfile reload rebuilds the same
commitment.

Because that `k` is then fixed for the life of the genesis state, two
*different* first payments signed under it would share one nonce across two
messages and expose the key. The wallet therefore never signs a second
message under it: `Wallet::finalise` stores the sigil it signed, every
transition is refused until that sigil is ratcheted on, and a retry resends
the stored sigil (`Wallet::pending_transaction`) rather than signing again.
The one way out is proving the pending sigil **dead**: a lifetime range for
its nullifier from the sigil's own anchor to the validator's signed root
shows it unpublished since, and the range's two ends show the anchor at
least `A` blocks behind the tip, which every block from then on rejects.
`Wallet::abandon_dead_finalisation` checks both, drops the sigil, and at
genesis draws a fresh `k` — sound because the dead sigil's commitment was
accepted nowhere, so the state is free to commit another. At most one sigil
under a key is ever alive, so two publications of one key — which consensus
could not stop if they arrived more than `B` blocks apart, and which would
leave the account unable to prove exclusion at its next spend — cannot arise
from the wallet's own retries.

The nonce pairs with the state's **`pubkey`** — the key its own spend exposes —
rather than with the upcoming key in `nullifier`. That is what makes Initialise
satisfiable at all: the relation checks `k` against `x = H(id)`, which is the
genesis state's pubkey, so a nonce riding with the upcoming key would have
nothing to check against. Worth confirming with the spec authors: it is an
inference from Initialise, not something the relations state.

The CLI's `finalise` persists the signed sigil *before* submitting it
(`src/cli/wallet.rs`). A failed submit leaves the account pending on that
sigil, and the next `finalise` resends it unchanged; a publisher answering
that the nullifier is already taken is therefore answering about this very
sigil — the only one the state ever signed — so the wallet proceeds to
`ratchet`. The publisher refuses a stale-anchored sigil at `submit`
(`SubmitError::StaleAnchor`, the same rule ingest applies, via
`Ledger::anchor_is_fresh`), and on that answer `finalise` proves the sigil
dead, drops it, and signs afresh in the same command. A root the publisher's
ledger has never had is a different answer (`SubmitError::UnknownAnchor`,
HTTP 503): the publisher is most likely behind the vRPC that signed it, so the
sigil stays pending and `finalise` says to resend later. No other path
re-signs a state, at any rotation index.

The keyfile (format-versioned; `Wallet::from_keyfile` refuses another
version) stores the committed `AccountState` whole, plus the wallet-only
material around it (seed, the BIP39 entropy it derives from, rotation index,
state blind, ID accumulator, issued-address counter, the pending sigil, the
transfer history, and the plaintext received and sent coins behind the
state's accumulator roots). Nothing secret is *only* in the file —
keys, nonce and blinds all re-derive from `(seed, accumulator, index)`, and
`Wallet::build` re-derives them on load so a keyfile cannot carry key material
that disagrees with its seed, and refuses one whose pending sigil is not
signed by the stored state's key over its commitment at its ledger state,
since `ratchet` matches the publication against that sigil. Storing the
struct rather than the handful of
non-derivable fields keeps one field list instead of two as the state grows its
finalisation half.

**The `accumulator` in those preimages is `StateRoot::digest()`** — the history
MMR root itself (the genesis root when no later root is supplied). The bound
value has to keep its meaning forever, and that root can: it is append-only, so
"the bound root is an ancestor of the current one" stays provable by an MMR
consistency proof against any later signed root (the spec's *Update Global
Accumulator* check), it is the ledger's own content commitment rather than a
derived index, and **every node shape signs it** — `Pruned` and `Archival`
maintain the same history MMR and produce identical `StateRoot`s over the same
history. The bound root is also the account's anchor until its first ratchet:
`genesis` sets the two equal, `initialise` holds the ID it derives the
identity and genesis key from to that anchor, and `Wallet::build` refuses a
keyfile where an unratcheted account's anchor and ID accumulator disagree —
so one ID cannot stand up two accounts anchored at different roots, each
proving exclusion only from its own.

Binding the accumulator is also what makes an identity **unique per point in the
chain** — the spec's requirement that an identity be unique with regard to a
block height/hash. The accumulator sits inside the identity preimage, so one
seed at a different accumulator is a *different* identity, with a different
genesis key and first nullifier, rather than a second instantiation of one.
Reusing the same pair reproduces the same genesis nullifier, so duplicates
collapse at finalization and only one can ever spend.

**Addresses commit to the ID, not to a key** — the spec's "commitment to an
account ID, blinded for recipient privacy". Varying `i` gives **diversified
addresses**: many valid at once, mutually unlinkable, so a payer holding one cannot
link it to payments made to another. Blinds derive from the seed, so the keyfile
persists only an issued counter (`addresses_issued`) and a seed-plus-counter
recovery restores every address. `AccountState.identity` pins the one identity;
`Wallet::new_address` issues; `wallet address --new` on the CLI.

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

Keys after genesis keep the demo's BIP32 rotation (child `index + 1`) — the spec's
freshly-random per-finalisation key is a separate, unaddressed divergence. As with
everything PCD-shaped here, nothing *enforces* these derivations (`Sigil::verify`
only checks a signature by whatever key signed); this makes the data flow carry the
right witnesses for a real circuit.

## Relations (`src/relations`)

The spec's relations as executable checkers. Each takes the witnesses a prover
would present — the claimed output state included — and constrains them against
each other, panicking on the first violated constraint. `state_transition` holds
the six account transitions (genesis, initialise, update ledgerState, ratchet,
incoming coin, outgoing coin); `exclusion`, `publication` and `coin` hold the
evidence checks they share.

**The consensus window `B` is a public input to the relations.** `initialise`
and `ratchet` take `window_blocks`, which `check_exclusion` and
`check_publication` check the evidence against: the verifier holds it as the
rule of the ledger the account lives on, the same value the ledger, publisher
and wallet are configured with, and never reads it off a witness. Nothing in
`src/relations` consults `parameters::B` directly.

**No relation verifies a validator signature**, since a circuit cannot verify
BIP340. Every root a relation checks against is one the account already commits
to, or a witness pinned by a hash-only proof: `check_publication` verifies the
inclusion proof *under the anchor the claimed state names*; `check_exclusion`
verifies tiles under whatever root the prover ended the range at and chains
that root to the claimed anchor (`ExclusionEvidence`), so the sigil's own
`anchor` field plays no part; and `check_ledger_state_advance` proves the
target root an append-only extension of what the account already held. The vRPC response types carry a `verify_against_root` for this — the
hash-only half of their `verify`. Whether a root was ever signed is the
wallet's question, settled out of circuit. No root is taken on faith: every
account starts at a real root, the genesis root at the least, and the genesis
leaf makes that root one a consistency proof can extend.

Relations thread an `Account { state, proof }` forward — each recursively
verifies the prior `proof` (the stub) and returns its own. The proof's public
inputs are the state's `anchor`, its sent-coins root and its finalised index;
every relation carries all three (`genesis` sets them, `initialise`/`ratchet`
move the anchor and the index, `outgoing_coin` moves the root, the rest pass
them through) and `Account::verify` holds each equal to the state's field,
the stand-in for the in-circuit constraint. Where a relation
needs the anchor's place in history — the start of the next exclusion range —
it takes a proof locating the root (its newest block, opened under it), never
a number.

`AccountState.initialised` records that an account's ID-derived fields —
`identity` and its genesis `pubkey` — have been checked. Only `initialise`
checks them, only a sigil publication sets the flag, and `ratchet` requires it.
The flag rather than the proof marker, because an account can advance its ledger
state or move coins before initialising, and any of those would replace a
`Genesis` marker while leaving those fields unchecked. An account whose fields
do not derive from its ID can therefore still be built and can still receive
coins — it just can never spend them.

`wallet::tests::a_wallet_satisfies_the_whole_relation_chain` drives one real
wallet through all six in order, each relation's output feeding the next, and
ends by asserting the chain's account equals the wallet's own state.

## What is real vs. stubbed

The demo implements the block-structured accumulator, real Keccak/SMT/MMR
proofs, crash-consistent persistence, and the live annex DA path. **Stubbed:** the client-side PCD
circuits — `TxProof`, and the `*Proof` markers each relation returns, whose
`verify()` is a no-op. Everything else in `src/relations` is real: signatures,
Merkle and MMR openings, hash derivations. The whole account model is written
"as if the PCD would exist," so the data flows carry the right witnesses and
only the recursive step is stubbed.

## Lifetime uniqueness (range non-inclusion)

The publisher enforces uniqueness only within the **window B**. Full **lifetime**
uniqueness is non-inclusion over the whole range from the account's anchor to
now, where the anchor is the root the account's current key became spendable
under — the spec's `AccountState` field of the same name (`AccountState::anchor`,
"the ledger MMR root in which this account was finalised"). For the genesis key
that is the root the **ID** bound at `generate` (which per spec *is*
`H(seed, com(ledger))`, so the key cannot predate that root); for every later
key it is the root the ledger had right after the block the sigil committing
it landed in. **Both ends of a range are roots, and each is located in
history by a proof rather than by a number**: the range carries the anchor
root's newest block commitment, verified as that root's newest leaf
(`BlockCommitment::verify_tip`), and ends at the newest leaf of the root the
tiles are checked under. There is no history-point or leaf-count witness
anywhere in an account, a proof, or a wallet; the servers look roots up by
root (`Ledger::history_leaf_count_of`). An account bound to the genesis root
has the genesis leaf as its anchor's newest block: its range starts there —
the widest span any account can be asked for. Note this is a property of the
accumulator an account *binds*, not of how it was created: an offline wallet
binds whatever root its device already knows (`Wallet::generate_at`), and
only `Wallet::generate` — no root at all — falls back to the genesis root.
The anchor is the root the account's *own* proof
chain attests — the ID binding for genesis, the previous transition's
publication after that — so successive range proofs stay consistent with the
account's history and need no server trust. The wallet still keeps one
advancing `ledger_state` (`latestLedgerAccumulator`) for root freshness; the
anchor is the pinned finalisation-side root, and the two coincide right after
a ratchet.

**An account's anchor is the root the ledger had right after the block its
sigil landed in.** A publication proof (`InclusionResponse`) is served under
that root, not the tip at query time — `Ledger::root_after`, with the block's
history path generated at that size (`MmrAccumulator::tip_inclusion_proof`)
— and `InclusionResponse::verify_against_root` requires the block to be the
root's *newest* leaf (`BlockCommitment::verify_tip`), so a proof re-signed at
a later tip fails. `relations::state_transition::check_advance` follows the
spec's `σ.anchor = σ.ledgerState = Π_publish.ledgerState` with that root, and
the next exclusion range starts at that root's newest block.

The spec's
construction ("extend range given overlapping non-incl proof") tiles the range with
**B-wide hops**: a window SMT root as of ordinal `o` proves non-inclusion over the B
blocks `[o-B+1, o]`, so tiles spaced ≤ B apart cover `[anchor, now]` contiguously —
`⌈(now − anchor)/B⌉` hops, each a `HistoricalNonInclusion` authenticated through the
tree of old states. The server pins tiles to a **fixed B-grid** (ordinals ≡ B−1
mod B, plus one tile at the tip): the verifier only needs ≤ B spacing, so grid
tiles cover any anchor, and every client's range then addresses the *same*
snapshots. Serving tiers (`tile_at_ordinal`): the live SMT (tip tile), a small
in-`Ledger` RAM cache (LRU, newest ordinals protected from eviction), a
**write-once disk store** (`<dir>/snapshots/<ordinal>.smt`, saved at commit time
when the live SMT *is* the grid snapshot — serialization only, no re-hashing;
loads authenticated against the history MMR), and last an O(B) deque rebuild.
The disk store is **archive-only** (`LedgerConfig::persist_snapshots`, set by
`unbounded_retention`, operator-tunable via `[archive] persist_snapshots` for
disk-constrained archives) — it grows without bound, so a vRPC persists nothing
and stays B′-bounded. Rebuilds are ~0.2 ms/nullifier (measured via
`crates/core/examples/snapshot_bench.rs`; the SMT library, not the hash, dominates that),
reloads effectively free.

**Built (interim, no PCD):** `RangeNonInclusion { anchor_block:
BlockCommitment, tiles: Vec<HistoricalNonInclusion> }` in
`ledger/mod.rs` — the unbounded `Vec` of window tiles, `verify` opening the
anchor block under the anchor root, walking every tile, checking overlap
coverage from the anchor block's ordinal (the tile ordinal is bound via
`MmrAccumulator::verify_inclusion_at`), and requiring the last tile to be the
newest leaf of the root the tiles verify under. Produced by
`Ledger::range_non_inclusion` on every ledger shape; served by the vRPC (within
B') and the archive (any gap — the dormant-client fallback) as
`RangeNonInclusionResponse` over `GET /non-inclusion-range/{hex}/{anchor}`,
with clients on both. Fully sound in the demo — the verifier re-checks every
tile — it just doesn't fit a circuit.

**Consumed client-side by a spend:** `Wallet::verify_lifetime_uniqueness` checks a
`RangeNonInclusionResponse` for the wallet's next nullifier against the wallet's *own*
anchor root and its own known `B` — the anchor is never read out of the
response, which is what stops a server shrinking the range (by opening a later
block, or by stopping short of the tip) to trivialise it. `src/cli/wallet.rs`'s
`finalise` runs it before submitting, tiles from the vRPC within B' and the
archive beyond, and then moves the wallet onto the range's signed root so the
sigil anchors where its exclusion evidence was checked.

**Still not enforced by the publisher.** Consensus keeps enforcing uniqueness over `B`
only. A publisher-side check would mean trusting a *client-supplied* anchor, which is
exactly the trivialisable case: the wallet's anchor is trustworthy to the wallet
because it is its own verified key history, but nothing transported alongside a sigil
binds an anchor to the account. That binding is the account-chain PCD — the
recursive `AccountValidityProof` the relations thread forward, still a stub — so
wire enforcement in once it exists.

**Later (with PCD):** replace the growing `Vec` with a **fixed-size** proof that folds
one B-hop at a time into a single constant-size object, produced by the archival node's
recursive prover. The `Vec` can't enter a circuit; the fold is what makes it bounded.

## Known divergences from the spec (account/coin side)

The consensus layer is faithful; these account-model gaps are all PCD-blocked and
tracked together:

- ~~No `finalisedOutgoingCoins` / `incomingCoinAccumulator` / `outgoingCoins`~~
  **Built**: the coin sets are accumulators whose roots `commit()` binds,
  with the sent coins as one append-only MMR plus a finalised index in place
  of two lists (see "What a client posts"). The sender's validity proof
  carries the anchor, the sent root and the finalised index as public inputs
  (`AccountValidityProof::{anchor, sent_root, finalised_index}`, held equal
  to the state's by `Account::verify`), and a coin proof opens the coin's
  leaf against the root at an index below the watermark
  (`CoinProof::{index, opening}`). The incoming-coin relation proves the coin
  unreceived by SMT non-inclusion and moves the root by the same proof; the
  outgoing relation appends to the sent MMR's peaks. No relation and no state
  holds a coin list; the wallet keeps the plaintext coins as witnesses. What
  remains interim: a proof reveals the coin's index and the sender's
  finalised count, on top of the linkability the anchor already gives.
- ~~No coin `time`~~ **Built**: a coin's time is the sender's anchor as carried
  by the coin proof (`CoinProof::time`), a root containing the finalisation;
  the leaf in the sender's accumulator is never re-timed, so a ratchet is
  one assignment to `finalised_index` and `check_advance` takes no coin
  witness. `Wallet::ratchet` (run by `wallet ratchet`, which also proves the
  publication root extends the wallet's ledger state and rotates the key
  schedule) moves the index and hands back the newly finalised coins timed at
  the new anchor; `Wallet::finalise` is the signing step. A coin finalised by
  an earlier ratchet is timed later than the root it landed under, so a fork
  rollback that loses the later root rolls it back too, conservatively; the
  sender reissues the proof. The `Coin` object has no bare `ledgerState`
  field: that root is the time itself. (`memo` was dropped from the spec.)
- ~~Coin proofs travel receiver-side, not sender-side~~ **Built (interim)**:
  `CoinProof` (`relations/coin.rs`, re-exported by the wallet crate) is the
  spec's sender-assembled coin proof — the `Coin` as it sits in the sender's
  sent coins, its MMR opening there, and the sender's `AccountValidityProof`
  at its current anchor, sent root and finalised index. The anchor is the
  coin's time (`CoinProof::time`, the spec's `c.anchor`), so the proof names
  one root and carries no consistency argument; `CoinProof::verify` checks
  the opening and `index < finalised_index` hash-only, and refuses a leaf
  carrying a time, since no sender's accumulator holds one. `Wallet::receive`
  credits only a timed coin, which `CoinProof::credited` produces.
  `wallet coin-proof <code>` builds it from the keyfile alone once `ratchet`
  has run, for a coin from any past ratchet (`Wallet::coin_proof`,
  `Wallet::finalised_coin`); `receive <proof>` verifies it, then checks the
  anchor is the validator's current signed root or one it provably extends
  (`AccountValidityProof::anchor_is_attested`, via `--vrpc`, archive beyond
  retention) and advances its own ledger state to that tip — then fetches a
  consistency proof from the coin's time and hands it to
  `Wallet::receive_proof`, which makes the relation's tie between the coin's
  time and the receiving account's ledger state
  (`incoming_coin::check_coin_anchor`, hash-only) before crediting. A receiver
  already at that root needs no service. `tests/cli_receive.rs` drives this
  through the binary against a real vRPC server. `receive` accepts only a
  coin proof; a bare coin code is refused, since only the sender's account can
  produce the proof. A coin is one payment by its identifier, so the committed
  `receivedCoins` accumulator, and the relation's check on it, refuse it a
  second time whatever time it carries. The wallet keeps the keys it has
  ratcheted on (`Wallet::ratcheted`) so no publication is ratcheted on twice,
  and refuses a keyfile whose rotation index is not that count. The coin's
  membership in the sender's sent coins below the finalised index is a real
  opening against the public inputs; only the proof's claim that those
  inputs are the attested state's is the PCD stub. A publisher paid in a fee
  coin can complete the same proof from Σ's validity proof and the
  publication proof of Σ's sigil, without the sender's help; accepting that
  form in the incoming-coin relation is not built yet.
- ~~Pruned nodes drop the inclusion accumulator~~ **Resolved**: every shape
  maintains the same history MMR, so all node shapes sign identical roots;
  `/inclusion` proof *service* stays on `Archival`/archive, per spec.
- ~~No authenticated inclusion *ordinal*~~ **Resolved**: an inclusion proof
  carries a `BlockCommitment` bound at its block's history ordinal, so a client
  can prove *which block* a past spend landed in. This is the spec's "verify
  sigil inclusion proof in the current block" constraint, which a flat
  all-sigils MMR cannot express.
- ~~The consensus accumulator is block-structured, not a flat sigil MMR~~
  **Resolved upstream**: the protocol spec's Accumulator section now specifies
  exactly this block-structured design — one history-MMR leaf per
  nullifier-bearing block, `hash(height ‖ smt_root ‖ sigil_root)`, with the
  block's sigils in a per-block binary tree. Only the older design-notes doc
  still sketches an insertion-order MMR of `(sigil, publisher)` tuples.
- **Key rotation after genesis is BIP32-deterministic** (child `index + 1`,
  `IDSeed::ephemeral_privkey`), where the spec draws each finalised state's next key
  at random. The *shape* now matches `Ratchet`: the account state carries two
  consecutive keys — `pubkey` (exposed by this state's spend) and
  `nullifier_pubkey` (upcoming) — and a ratchet shifts each down one slot, which is
  the spec's `σ.pubkey = Σ.nullifier`. The key this state's spend just exposed is
  not committed state; `Wallet::last_nullifier` re-derives it from
  `(seed, accumulator, index - 1)` for `ratchet`. Only the source of the keys
  diverges: a bump of the rotation index, not a fresh draw, so the whole schedule
  reconstructs from `(seed, accumulator, index)` and none of it needs backing up.
  Genesis itself follows the spec (`H(seed, com(ledger))` — see Account keys).
- **The sigil `anchor` is checked for freshness, but not against a fork.**
  `Ledger::ingest_block` rejects a sigil whose anchor does not name one of the
  last `A` roots of *this* ledger's own history (the protocol spec's system
  parameter `A`; `MmrAccumulator::root_at_leaf_count` computes each candidate
  root as a historical view over the same unpruned MMR node store
  `consistency_proof_between` already relies on). What is still unchecked is
  fork-consistency: nothing confirms the named root agrees with *this*
  fork specifically, only that it is a recent root of *some* history — that
  waits on fork handling the demo does not have.
- **The archive serves full-history publication proofs, which the spec does
  not ask of it.** The spec's archival node stores "all sigils (but not
  signatures)" and serves only *exclusion* proofs; publication proofs are the
  vRPC's, and the payment flow has the sender fetch its own right after
  publishing. The demo's archive additionally answers "was this nullifier
  *ever* accepted?" from the nullifier alone — how a sender ratchets on an
  old publication — and storing full 192-byte sigil records (signature and
  challenge included)
  is that capability's cost: the inclusion leaf commits to the signature, so
  serving a recomputable proof to someone who holds only the nullifier
  requires the preimage. Considered and deferred: a hash-only log
  (`(nullifier, leaf_hash)`, 64 B/sigil) where the *requester* supplies the
  sigil preimage — spec-faithful and smaller, but a wallet that lost its
  sigil could no longer ratchet on an old publication, for a saving the demo
  doesn't need; revisit if archive disk
  pressure becomes real or once the PCD settles the query patterns.
- **TODO (decide): bundle annotation — publisher pubkey vs. address.** The
  protocol spec's Sigil-bundle section now says sigils are annotated with the
  publisher's *address* (earlier revisions said "ID"); the code annotates with
  the publisher's x-only **pubkey**, which the bundle signature is verified
  under. An address annotation would let a future fee-claim circuit open the
  annotation against the publisher's own account (the same address-equality
  check as receiving a coin), but an address cannot verify a signature — and a
  leaf binding an address *not* cryptographically tied to the verified signing
  key would let any publisher attribute its sigils to someone else's address,
  breaking preconfirmation accountability. If the spec wording is deliberate,
  the sound shape is additive: carry both the signing key and a fee address in
  the bundle (address inside the signed preimage) and bind both in the
  inclusion leaf — a consensus-format change, so do it together with the fee
  design, not before. Pending: confirm intent with the spec authors (publishers
  also have no accounts/addresses in the demo yet).

## Conventions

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
- `cargo fmt` / `cargo clippy` clean before review.
- e2e tests in `crates/cli/tests/` (e.g. `wallet_vrpc_publisher.rs`).
- **Comments describe what the code is and does, succinctly.** No "this is not
  X" contrasts, no design-history narration; state rationale only where a
  constraint is invisible in the code itself.
- **Tracked content is self-contained.** Comments, docs, commit messages, and
  PR bodies must be understandable in place: never reference the gitignored
  `prds/` scratchpad, its decision labels ("D1"), the conversations the work
  came out of, or this `CLAUDE.md` file (it may be removed) — restate the
  reasoning where it is needed.
