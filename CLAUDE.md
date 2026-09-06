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

## What a client posts

The unit written to DA is a **bundle**: `Bundle { publisher, sigils, sig }`
(`claim::sigil`) — the sigils a publisher collected, annotated with its x-only
identity and BIP340-signed over a fixed canonical preimage
(`bundle_signing_message`, protocol format: `publisher ‖ count_le ‖ sigil…`, each
sigil in its 160-byte `canonical_bytes` form including the anchor). Ingest verifies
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
(`src/claim/sigil/mod.rs`). It carries the **nullifier** of the state it spends —
the old ephemeral x-only pubkey `P` — a **commitment to the new account
state** `σ`, an **anchor** (the signer's most recent `StateRoot::digest()`), and a
BIP340 Schnorr signature by `P` over commitment + anchor. Publishing it atomically
nullifies the old state (by exposing `P`) and commits to the next one; the publisher
bundles sigils onto the DA layer and consensus tracks their nullifiers. A sigil's
nullifier is therefore *always* an x-only pubkey. The anchor is carried and signed
but **not yet checked** — it is there for a future cross-fork replay check, which
needs fork handling the demo does not have.

**Coins are not posted to DA.** A coin is the value object that moves between
accounts: `send` emits one, it is transmitted off-chain to the recipient as a
`CoinCode { identifier, recipient, amount, nullifier }`, and `receive` credits it
after checking the sender's sigil landed. The full handoff is the spec's **coin
proof** (`CoinProof`): the code plus the sender-fetched exclusion + publication
responses (and the stub finalisation proof), which the receiver verifies
offline against the pinned validator — the bare code with a receiver-side
lookup remains the fallback. A coin's validity/uniqueness lives in the
account's client-side PCD (stubbed here), not in a DA publication.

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
what a rewrite cannot survive is the `identifier`, which is
`H(account_state_hash ‖ index_be ‖ recipient ‖ amount_le)`
(`claim::coin::coin_identifier`, protocol format). The identifier lands in the
sender's `sent_coins`, which `cm(σ)` commits to and the sigil signs onto DA — so
the published sigil transitively commits to payee and amount, and the eventual
coin proof enforces both. Deriving the identifier is a deliberate departure from
the spec's "coinID is a random string whose construction the circuit need not
check": it is what carries that binding.

The abstract `Claim`/`Resource`/`State` model in `src/lib.rs` (the seam in
`src/state`) frames *both* as "claims" — **coins** (serial number = coin id, unique
relative to the receiving account) and **accounts** (serial number = pubkey, unique
relative to the ledger) — but that is the theory the seam is shaped for; concretely
only account-transition sigils reach the DA layer.

Validity is a client-side PCD proof; on the ledger side, validity is just the
validator's signature over the state root.

## Consensus state (one accumulator, block-structured)

Maintained per DA block; the demo lives in `src/ledger`. Only **nullifier-bearing**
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
   the spec's `(sigil, publisher)` tuple: `H(nullifier ‖ cm(σ) ‖ sig ‖ publisher)`,
   one flat tagged `hash_bytes` (`claim::sigil::inclusion_leaf`) over fixed-width
   components. The tree is `merkle_cbt`'s complete binary tree — its shape is
   fixed by the leaf count, with no duplicated trailing node — and
   `hash_bytes`/`hash_pair` tag separation rules out leaf/inner-node ambiguity.
   Answers "was this ever accepted?" → **finality**.
2. **Non-inclusion SMT** — sorted, merklized set of the nullifiers in the last
   `window_blocks` (**B**), its post-block root in that block's history leaf.
   Answers "is this unspent right now?" → **uniqueness** within the window.
3. **History MMR** itself — authenticates both of the above at a specific block
   **ordinal**, so old proofs check against the current signed root.

An inclusion proof is therefore two levels (`claim::sigil::InclusionProof`): a
path from the sigil's leaf to its block's `sigil_root`, then the block's
`BlockCommitment` — height, ordinal, both roots, and an MMR path bound at that
ordinal via `MmrAccumulator::verify_inclusion_at`. It attests *which transition*
landed, *who submitted it*, and *in which block* — the last of which is what the
account-chain PCD needs and a flat all-sigils MMR cannot express.

A current-window non-inclusion proof is just a tip-anchored historical one, so
both share the `HistoricalNonInclusion` type; on an empty ledger there is no leaf
to anchor to and the proof is `None`, under a signed root that is the empty root.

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

### Two windows

- **B = `window_blocks`** — the uniqueness window. An SMT entry expires after B
  nullifier-bearing blocks. Same value everywhere.
- **B' = `retention_blocks` ≥ B** — how far back a server will *serve* historical
  proofs. Retention does **not** change the root; it only bounds reach.

## Services (one binary, `glass node`; `src/cli/node.rs`)

`glass node` runs one shared `Ledger<S>`, one DA scan loop, one committer. Config sections
toggle roles (`[publisher] enable = true`, `[vrpc]`, `[archive]`), bitcoin.conf
style. The ledger takes the most capable shape any enabled role needs:

- **Publisher** (`src/publisher`) — accepts client transactions, enforces uniqueness,
  bundles sigils to DA, and commits scanned blocks into its ledger view. Rejects a
  uniqueness proof whose SMT root isn't among the last B. It holds a `PublisherKey`
  — its **protocol identity**, which signs the bundles it publishes — but **no
  root-signing key**: the `ValidatorKey` that attests roots for clients lives on the
  vRPC/archive, and `glass node` mints one of those and shares it across the enabled
  serving services. Three distinct keys are in play: the DA *funding* key (`secret`,
  signs the Bitcoin tx — pure plumbing), the publisher identity
  (`[publisher] secret`), and the validator's root-signing key
  (`validator_secret`).
- **vRPC** (`src/vrpc`) — signs the state root and serves non-inclusion / inclusion /
  range / consistency proofs. `Vrpc` = `Pruned` (window queries only);
  `FullVrpc` = `Archival`.
- **Archive** (`src/archive`) — `Ledger<Archival>` with unbounded retention; keeps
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
`send` non-inclusion of its next nullifier, a `receive`/`confirm` inclusion of the
sender's spend — sourced vRPC within B', archive beyond. Wallet: `src/wallet`,
`src/cli/wallet.rs` (`advance_anchor`, `try_advance_anchor`, `anchor_history_leaves`).

## Account ID, addresses, and keys

Everything account-side hangs off the spec's **ID** — `(randomSeed,
ledgerAccumulator)` — fixed once at `Wallet::generate` and never moved. Four
preimages derive from it, domain-separated by a leading tag byte and all
**protocol format** (`src/resource/id.rs`, documented side by side there):

| quantity | preimage | role |
|---|---|---|
| identity | `H(0x01 ‖ seed ‖ accumulator)` | what addresses commit to |
| genesis key | `H(0x02 ‖ seed ‖ accumulator)` | nullifies the first transition |
| address blind | `H(0x03 ‖ seed ‖ i_le)` | per-index, so blinds are re-derivable |
| address | `H(0x04 ‖ identity ‖ blind_i)` | a diversified address |

(`0x05` tags the re-hash step of the digest→scalar mapping.) Ephemeral keys
after genesis are the BIP32 children at `index + 1`
(`IDSeed::ephemeral_privkey`), so the whole key schedule — and with it all three
keys a state carries — reconstructs from `(seed, accumulator, index)`. The tags
matter: identity and genesis key hash the *same two inputs*, and
nothing else keeps the digest and the key scalar apart.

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
consensus (`Ledger` ingest) rather than in-circuit. So `Wallet::send` uses the
committed nonce at index 0 and BIP340's own message-derived nonce afterwards,
where it cannot repeat across two different states. No later state carries a
nonce at all: a committed value nothing ever matches would only mislead the
circuit that eventually reads it.

**The genesis nonce is drawn fresh per attempt**, which is what removes the
reuse hazard rather than any wallet bookkeeping. The genesis state is never published — the spec's Genesis needs no
on-chain publication — so nothing outside the wallet has pinned `cm(σ0)`, and a
retry after a failed submit may simply commit a different `k`. Two attempts then
sign different messages under different nonces, which leaks nothing. The `k`
that signed is retained (`Wallet::genesis_nonce`) as the witness the Initialise
proof opens: it is the one piece of key material the seed cannot reproduce.

The nonce pairs with the state's **`pubkey`** — the key its own spend exposes —
rather than with the upcoming key in `nullifier`. That is what makes Initialise
satisfiable at all: the relation checks `k` against `x = H(id)`, which is the
genesis state's pubkey, so a nonce riding with the upcoming key would have
nothing to check against. Worth confirming with the spec authors: it is an
inference from Initialise, not something the relations state.

The CLI's `send` deliberately does not persist on a failed submit
(`src/cli/wallet.rs`), so a retry re-signs at the same rotation index with the
same ephemeral key rather than burning it. That is safe here precisely because
the one constrained nonce is redrawn on each attempt and every other signature
uses a message-derived one.

The keyfile stores the committed `AccountState` whole, plus the wallet-only
material around it (seed, rotation index, state blind, ID accumulator, the two
history points, issued-address counter). Nothing secret is *only* in the file —
keys, nonce and blinds all re-derive from `(seed, accumulator, index)`, and
`Wallet::build` re-derives them on load so a keyfile cannot carry key material
that disagrees with its seed. Storing the struct rather than the handful of
non-derivable fields keeps one field list instead of two as the state grows its
finalisation half.

**The `accumulator` in those preimages is `StateRoot::digest()`** — the history
MMR root itself (the empty MMR's all-zero root for a cold account). The bound
value has to keep its meaning forever, and that root can: it is append-only, so
"the bound root is an ancestor of the current one" stays provable by an MMR
consistency proof against any later signed root (the spec's *Update Global
Accumulator* check), it is the ledger's own content commitment rather than a
derived index, and **every node shape signs it** — `Pruned` and `Archival`
maintain the same history MMR and produce identical `StateRoot`s over the same
history. An *empty* accumulator degrades `generate_at` to the cold binding rather
than pinning an anchor its accumulator could not back.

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
device knows; `Wallet::generate` falls back to the empty one. A warm
`generate_at` also anchors the account's `ledger_state` at that root — the
spec's Genesis constraint (set `ledgerState` to the bound accumulator) — so a
warm wallet has no trust-on-first-use window: every later root must prove
itself an append-only successor by consistency proof. Only a cold wallet still
TOFUs its first real root. A stale or empty root
is sound — it only lengthens the genesis lifetime-uniqueness range, and the empty
root degenerates to the full-history range (`Wallet::range_anchor()` widens
`HistoryPoint::GENESIS` to the first leaf) that is the defined fallback. Consequently `next_nullifier()` is **stable from birth**:
later anchoring never moves it, so an address handed out at creation stays valid.

Keys after genesis keep the demo's BIP32 rotation (child `index + 1`) — the spec's
freshly-random per-finalisation key is a separate, unaddressed divergence. As with
everything PCD-shaped here, nothing *enforces* these derivations (`Sigil::verify`
only checks a signature by whatever key signed); this makes the data flow carry the
right witnesses for a real circuit.

## What is real vs. stubbed

The demo implements the block-structured accumulator, real Keccak/SMT/MMR
proofs, crash-consistent persistence, and the live annex DA path. **Stubbed:** the client-side PCD
circuits (`TxProof` / `StateTransitionProof` are no-ops) — everything is modeled "as
if the PCD would exist," so the data flows carry the right witnesses and only the
recursive `verify()` is a no-op.

## Lifetime uniqueness (range non-inclusion)

The publisher enforces uniqueness only within the **window B**. Full **lifetime**
uniqueness is non-inclusion over the whole range `[anchor, now]`, where `anchor` is
the point the account's current key became spendable — the spec's `AccountState`
field of the same name (`AccountState::anchor`, "the ledger MMR root in which this
account was finalised"). The wallet tracks the ordinal form of that point as
**`Wallet::key_anchor`**, a **`HistoryPoint`** — the newtype (`ledger/mod.rs`,
beside `BlockHeight`) naming a moment in ledger history by its history-MMR leaf
count, with `tip_ordinal()` as the one place the 1-based-count ↔ 0-based-ordinal
conversion lives. The key anchor is the point of the root the **ID** bound at
`generate` for the genesis key (which per spec *is*
`H(seed, com(ledger))`, so it cannot predate that root), and the root the
committing sigil was signed against for every later key (a sigil cannot land
before its own anchor). It is a sound *lower bound* on the key's real point of
origin, so `[key_anchor, tip]` covers everything from the moment the key became
spendable. A cold-generated account bound the *empty* accumulator, so its anchor
is `HistoryPoint::GENESIS` and `Wallet::range_anchor()` widens it to the first
leaf — the full-history fallback, still a real lower bound, just the weakest
one. Anchoring at the signed-against root is the design, not an approximation:
it is the point the account's *own* proof chain attests — the ID binding for
genesis, the previous transition's anchor after that — so successive range
proofs stay consistent with the account's history and need no server trust.
The wallet still keeps one advancing `ledger_state`
(`latestLedgerAccumulator`) for root freshness; `key_anchor` is the separate,
pinned finalization-side coordinate. The spec's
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
`examples/snapshot_bench.rs`; the SMT library, not the hash, dominates that),
reloads effectively free.

**Built (interim, no PCD):** `RangeNonInclusion { anchor, tip, tiles:
Vec<HistoricalNonInclusion> }` in `ledger/mod.rs` (endpoints are `HistoryPoint`s)
— the unbounded `Vec` of window
tiles, `verify` walking every tile and checking overlap coverage of the ordinal range
(the tile ordinal is bound via `MmrAccumulator::verify_inclusion_at`). Produced by
`Ledger::range_non_inclusion` on every ledger shape; served by the vRPC (within
B') and the archive (any gap — the dormant-client fallback) as `RangeNonInclusionResponse`
over `GET /non-inclusion-range/{hex}/{from}/{to}`, with clients on both. Fully sound in
the demo — the verifier re-checks every tile — it just doesn't fit a circuit.

**Consumed client-side by a spend:** `Wallet::verify_lifetime_uniqueness` checks a
`RangeNonInclusionResponse` for the wallet's next nullifier against the wallet's *own*
`key_anchor` and its own known `B` — the anchor is never read out of the
response, which is what stops a server shrinking the range (to `[now, now]` or to a
short tip) to trivialise it. `src/cli/wallet.rs`'s `send` runs it before publishing,
tiles from the vRPC within B' and the archive beyond.

**Still not enforced by the publisher.** Consensus keeps enforcing uniqueness over `B`
only. A publisher-side check would mean trusting a *client-supplied* anchor, which is
exactly the trivialisable case: the wallet's anchor is trustworthy to the wallet
because it is its own verified key history, but nothing transported alongside a sigil
binds an anchor to the account. That binding is the account-chain PCD
(`StateTransitionProof`), still stubbed — wire enforcement in once it exists.

**Later (with PCD):** replace the growing `Vec` with a **fixed-size** proof that folds
one B-hop at a time into a single constant-size object, produced by the archival node's
recursive prover. The `Vec` can't enter a circuit; the fold is what makes it bounded.

## Known divergences from the spec (account/coin side)

The consensus layer is faithful; these account-model gaps are all PCD-blocked and
tracked together:

- **No `finalisedOutgoingCoins` / `incomingCoinAccumulator` / `outgoingCoins`.**
  `AccountState` holds flat `Vec<CoinId>` hashed inline in `commit()`, so a coin has no
  Merkle inclusion surface. The spec proves coin validity as inclusion in the account's
  `finalisedOutgoingCoins` accumulator.
- **No finalization / coin `time`.** `StateTransitionProof::finalise` doesn't move coins
  to a finalised set or set coin times; the spec's "time is set on account finalization"
  is unmodeled, so a coin's valid non-inclusion range can't be derived from its time.
  The `Coin` object also has no bare `ledgerState` field: that root — the
  ledger state containing the sender's finalisation, which a fork rollback
  would consult — travels authenticated inside the coin proof's publication
  response instead, and nothing can consume it for rollback until fork
  handling exists. (`memo` was dropped from the spec.)
- ~~Coin proofs travel receiver-side, not sender-side~~ **Built (interim)**:
  `CoinProof` (`src/wallet`) is the spec's sender-assembled coin proof — the
  coin code, the stub finalisation proof, the **exclusion** of the sender's
  nullifier as of the block before its publication, and the **publication**
  proof — one hex handoff string, whose publication-side signed root is the
  coin's `ledgerState` (`CoinProof::ledger_state`).
  `wallet coin-proof --coin <code>` assembles it once the sigil lands;
  `receive <proof>` verifies it locally against the pinned validator with no
  proof-service round-trip (`--vrpc` is then only used to advance the
  anchor). The exclusion tile is fetched *post*-landing: the historical
  window immediately preceding the publication block is the same evidence a
  pre-publication fetch would pin, so nothing persists between `send` and
  `coin-proof` — and since any tile whose window overlaps the publication
  block would carry the nullifier and fail, a verifying tile sits at exactly
  that ordinal, which is the spec's `t' − t < B` at a one-block gap. The
  finalisation component stays the PCD stub. `receive` takes either handoff
  and tells them apart by encoding: given a bare coin code it assembles the
  same `CoinProof` itself from the vRPC/archive and verifies that, so a coin
  is never credited on a weaker check than a sender-assembled proof.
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
  `(seed, accumulator, index - 1)` for `confirm`. Only the source of the keys
  diverges: a bump of the rotation index, not a fresh draw, so the whole schedule
  reconstructs from `(seed, accumulator, index)` and none of it needs backing up.
  Genesis itself follows the spec (`H(seed, com(ledger))` — see Account keys).
- **The sigil `anchor` is signed but unchecked** — no fork handling exists to check it
  against; enforcement waits on fork handling the demo does not have.
- **The archive serves full-history publication proofs, which the spec does
  not ask of it.** The spec's archival node stores "all sigils (but not
  signatures)" and serves only *exclusion* proofs; publication proofs are the
  vRPC's, and the payment flow has the sender fetch its own right after
  publishing. The demo's archive additionally answers "was this nullifier
  *ever* accepted?" from the nullifier alone — the receiver-side fallback for
  old spends — and storing full 160-byte sigil records (signature included)
  is that capability's cost: the inclusion leaf commits to the signature, so
  serving a recomputable proof to someone who holds only the nullifier
  requires the preimage. Considered and deferred: a hash-only log
  (`(nullifier, leaf_hash)`, 64 B/sigil) where the *requester* supplies the
  sigil preimage — spec-faithful and ~60% smaller, but it makes old-spend
  proofs sender-only (the receiver fallback and `confirm` beyond `B'` stop
  working) for a saving the demo doesn't need; revisit if archive disk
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

- **Hashing is MORPS Keccak everywhere** — `src/hash.rs` (`hash_bytes` /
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
- e2e tests in `tests/` (e.g. `tests/wallet_vrpc_publisher.rs`).
- **Comments describe what the code is and does, succinctly.** No "this is not
  X" contrasts, no design-history narration; state rationale only where a
  constraint is invisible in the code itself.
- **Tracked content is self-contained.** Comments, docs, commit messages, and
  PR bodies must be understandable in place: never reference the gitignored
  `prds/` scratchpad, its decision labels ("D1"), the conversations the work
  came out of, or this `CLAUDE.md` file (it may be removed) — restate the
  reasoning where it is needed.
