# Consensus and proof services

Read for ledger, accumulator, retention, persistence, or proof-serving changes.
See [HTTP routes](../API.md) and the [protocol specification](spec.md).
The history accumulator also has a [design paper](history-accumulator.pdf)
and its [LaTeX source](history-accumulator.tex).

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
it is bound to, and why the whole state root (not one hand-picked field of it)
can be the value an ID binds.

Three structures hang off that one root:

1. **Per-block sigil tree** (`ledger/block_tree.rs`) — a binary Merkle tree over
   the block's accepted sigils, its root in that block's history leaf. The leaf is
   the spec's `(sigil, publisher)` tuple:
   `H(nullifier ‖ cm(σ) ‖ sig ‖ publisher)` — one flat tagged `hash_bytes`
   (`claim::sigil::inclusion_leaf`) over fixed-width components. The tree is `merkle_cbt`'s complete binary tree — its shape is
   fixed by the leaf count, with no duplicated trailing node — and
   `hash_bytes`/`hash_pair` tag separation rules out leaf/inner-node ambiguity.
   Answers "was this ever accepted?" → **finality**.
2. **Non-inclusion SMT** — sorted, merklized set of the nullifiers in the last
   `uniqueness_window` (**B**), its post-block root in that block's history leaf.
   Answers "is this unspent right now?" → **uniqueness** within the window.
3. **History MMR** itself — authenticates both of the above at a specific block
   **ordinal**, so old proofs check against the current root.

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
or an incompatible version. `glass node` exits with status 65 when it refuses
its data directory this way, so a supervisor can tell "re-sync into a fresh
directory" from other startup failures; the demo deploy does exactly that.

A disk-backed ledger keeps the history MMR (`history/`), the archival sigil
log (`sigils`, `sigil_blocks`), and the retained blocks (`blocks.<n>.log`,
`ledger/block_log.rs`) in append-only files, and the small sidecar
(`state.bin`) checkpoints how far to keep each, with the scan trail. Every
append is synced before the sidecar that covers it is atomically replaced,
and `Ledger::open` truncates each file back to its checkpoint, so a crash
reopens at the last checkpoint and the scan re-ingests what was cut. A
checkpoint therefore writes the trail and counts, not the retained history.
Blocks that leave retention stay in the block log as a counted prefix until
they outweigh the retained blocks; then the retained blocks are written to
the next `blocks.<n+1>.log`, synced, the sidecar switched to it, and only
then the old file removed. Open removes whichever of the two a crash left
behind. An unbounded-retention archive never drops a block, so it never
rewrites the log. This layout is sidecar format 12; a directory written in an
earlier format is refused like any other and re-synced, not migrated.

### System parameters and the two windows

**A** and **B** are consensus parameters: every service and wallet of a network
runs the same pair, and changing either changes which sigils the ledger accepts.
Each network configures its own (`max_anchor_age` and `uniqueness_window` in
configs, `--max-anchor-age` and `--uniqueness-window` on the node and wallet);
`MAX_ANCHOR_AGE` and `UNIQUENESS_WINDOW` in `crates/core/src/parameters.rs` are
only the defaults. Shipped networks run `uniqueness_window = 200` and
`max_anchor_age = 100`. The ledger sidecar records both, and `Ledger::open`
refuses a data directory written under other values (exit 65, as above); see
[Consensus version](#consensus-version).

- **A** (`max_anchor_age`) — anchor freshness. `Ledger::ingest_block` rejects a
  sigil whose `anchor` is not one of the last A roots of its own history, and
  the publisher refuses one whose anchor would age out before its bundle lands.
- **B** (`uniqueness_window`) — the uniqueness window. A nullifier is admitted
  into nullifier-bearing block `n` only if it is in none of blocks `(n − B, n]`, so one published in block `j` is spendable
  again in block `j + B`: ingest checks a candidate block against the SMT minus
  the block that would leave the window with it (`Ledger::nullifier_is_spent`,
  which the publisher applies ahead of time), and expires that block before
  applying the new one.
- **B' = `retention` ≥ B** — how many recent nullifier-bearing blocks a node
  keeps in full; the history MMR is always kept whole. What a server can *serve*
  follows from this. Retention does **not** change the root, but it cannot fall
  below `B`: expiry reads each block leaving the window back from the retained
  blocks. `B' = B` is valid and is what a node without a vRPC or archive
  runs; each block beyond `B` lets a vRPC rebuild a window one block further
  back, and only the tip window is servable at `B' = B`. The node refuses a
  `[vrpc] retention` below `B` at startup. This minimum is local to a node's
  storage, not a rule peers must agree on.

Nodes, `WalletService` and the CLI refuse at startup a pair outside
`1 ≤ A ≤ B` (`Consensus::check_bounds`; `A = B` is allowed), and so do the
ledger's own constructors, together with `retention ≥ B`
(`LedgerConfig::check_bounds`): `Ledger::new` panics, and `Ledger::open`
returns `InvalidInput` before reading the data directory. Only test fixtures
skip the check, through `Ledger::new_for_testing` and its siblings (compiled
for tests and the `testing` feature), to keep the default `A` with a small `B`
or to isolate window expiry from anchor freshness. Lifetime
uniqueness never depends on `A`, but two other rules need `A ≤ B`, both tight at
`A = B` (tested at that boundary by
`a_rescanned_bundle_never_lands_twice_at_a_equal_to_b` and
`ratchets_a_sigil_landing_a_equal_to_b_blocks_after_its_range`):

- **Reorg idempotence.** A bundle from block `n`, anchored at `a`, scanned again
  at `n'` after a DA reorganisation (see below) is refused as spent while
  `n' − n < B` and as stale once `n' − a > A`. With `n − a ≥ 1` the two cover
  every `n'` exactly when `A ≤ B`.
- **Ratchetability.** The wallet anchors its sigil at the root `t` its exclusion
  evidence ends at. Ingest admits the sigil into block `n` while `n − t ≤ A`;
  the ratchet relation composes evidence and publication only while
  `n − t ≤ B`. With `A > B` a sigil could land too late to ratchet with the
  evidence its wallet stored, though fresher evidence may still work.

Both upper bounds are inclusive. The publication check rejects `gap ≥ B`, but
the gap counts only the blocks in between (`gap = n − t − 1`), so `n − t = B`
passes.

The relations bound the gap between an exclusion range's end and the block a
sigil lands in by `B`: within `B` blocks the window still covers the gap, so
consensus itself rules out a publication there. A sigil that lands later than
that is not stuck in the relation — a prover can fetch a range reaching further,
ending at any root within `B` of the landing block and chained to the anchor the
claim names (`/non-inclusion-range/{nullifier}/{anchor}/{end}`). The wallet,
though, ratchets with the range it stored when it signed, which ends at the
sigil's anchor, and consensus admits a landing up to `A` blocks after that
anchor — the ratchetability bound above. There is no
rangeless case: an account bound to the genesis root ranges from the genesis
leaf, like any other account from its anchor's newest leaf.

### Sequencing modes

`Consensus` also carries the network's `Sequencing` mode
(`crates/core/src/parameters.rs`), set per deployment by `sequencing` in the
config:

- **L1 sequencing** (`l1`, the default) is everything above: a ledger block is
  the sigils accepted from one DA block's bundles, and the publisher signs
  receipts.
- **Validator sequencing** (`validator`): the validator orders admitted sigils
  into ledger blocks itself. `Publisher::sequence`, run every
  `[validator] block_time_ms`, calls `Ledger::sequence_block`, which applies the
  ingest rules to the front of the queue, appends the accepted sigils as the
  next block, whose height (the history leaf's height component, so the leaf
  format is unchanged) is its ordinal rather than a DA height, and signs the
  root. The publisher logs the whole block (`Sequenced` in
  `bundles.jsonl`) and the ledger checkpoints it while the ledger is held, so
  no co-located service shows a root a crash could take back; on restart a
  logged block the ledger lacks is applied again. The receipt is the
  validator's (`ValidatorKey::receipt`), so a node that publishes must run the
  validator.

  Blocks reach the DA layer afterwards in **batches**
  (`crates/core/src/ledger/batch.rs`): each flush posts every block not yet
  posted as one payload, with one batch in flight at a time, so about one
  per DA block; a lost batch is posted again byte for byte. Under this mode
  `Ledger::ingest_block` reads payloads as batches and ignores bundles. It
  replays blocks in ordinal order (`Ledger::apply_block`), holding one that
  arrives ahead of a gap, skipping one it already has, and refusing one whose
  root the pinned validator (`LedgerConfig::validator`, `[validator] pubkey`)
  did not sign, whose publisher is not the pinned one, or that holds a sigil
  the rules reject. A signed block
  that does not reproduce its signed root is a violation: `commit_block`
  returns an error without checkpointing, and the node stops. The validator
  scans its own batches back as blocks it already holds.

  On the validator's node the explorer reads the blocks from the publisher's
  record rather than the DA layer, and labels each `sequenced`, `posted` or
  `l1_confirmed` ([explorer API](../API.md#explorer)); a node that only scans
  lists the blocks it has scanned back. The second demo node,
  [`deploy/glass_coins_l2.toml`](../deploy/glass_coins_l2.toml), runs this
  mode on a network of its own beside the L1-sequenced demo.

The mode and the pinned validator are part of a data directory's identity,
like the consensus and the publisher.

### Consensus version

A network is identified by its `Consensus` (`crates/core/src/parameters.rs`):
`CONSENSUS_VERSION`, which any change to a hash preimage, wire or persistence
format, ingest rule or relation bumps, together with its `A`, `B` and
sequencing mode. Two parties agree on which sigils the ledger accepts, and so
on every root, only if all four match. On chain, networks are already kept apart by the DA txid marker
(`marker`): a node scans only transactions whose txid starts with it, so the
ledger and its roots do not commit to the consensus. The marker is node-only
DA identity: nodes scanning different markers see different transactions and
diverge, so a node treats it like the consensus; wallets never see it.

The consensus travels with every root a wallet relies on and every status:

- The ledger sidecar records the consensus and the marker, and `Ledger::open`
  refuses a data directory written under another version, `A`, `B` or marker.
  `glass node` then exits 65 and the deploy moves the data directory aside and
  re-syncs, so a version bump re-syncs every node.
- The validator answers `GET /root/{root}` with a `RootAttestation`: the signed
  root with its ledger's consensus and marker. `ValidatorClient::attest`
  refuses one made under another consensus than the wallet's
  (`Error::OtherConsensus`), so no root is accepted across a mismatch.
- Every proof the vRPC and archive serve carries their ledger's consensus
  (`AttestedResponse::consensus`), and the wallet's `VrpcClient` and
  `ArchiveClient` refuse one served under another (`Error::OtherConsensus`)
  before looking at it: the wallet checks every proof it receives, not only
  what the publisher and validator say. A node that relays the signatures of
  a validator at `[validator] url` compares the consensus and marker of each
  `RootAttestation` with its own and relays nothing across a mismatch: the
  proof goes out unsigned, nothing is cached, and the first refusal is logged.
  A relayed signature thus never reaches a wallet from a validator on another
  network, and a wallet on another consensus is refused by the proof itself.
- The publisher, vRPC and archive report `consensus_version`, `max_anchor_age`,
  `uniqueness_window` and `marker` in `/status`. `WalletService::publish`
  compares the publisher's consensus with the wallet's once per process, after
  signing and before its first submission, and refuses a mismatch
  (`Error::OtherConsensus`).

A wallet's version is always the build's `CONSENSUS_VERSION`; its `A` and `B`
come from its configuration.

### DA reorganisations: the ledger never rolls back

The ledger is the validator's: a block, once ingested, is never removed, even
if the DA block it was scanned from is later orphaned. Every root the
validator has attested therefore stays a prefix of every later root, and
nothing a wallet holds is invalidated by a reorganisation. The DA chain is
where the ledger's bundles are made available; the leaf's height is the height
of the DA block the node scanned them from, which need not increase along the
ledger after a reorganisation.

The scan loop (`crates/node/src/cli.rs`, `scan`) asks the DA backend for every
block, including blocks without publications, and keeps the last
`SCAN_TRAIL_LEN` (25) scanned blocks' heights and hashes as the **scan trail**
in the ledger checkpoint (`Ledger::trail`). A block whose parent hash is not
the last scanned block's — or, while waiting for a block, a last scanned block
no longer on the best chain, which catches a shorter replacing chain — is a
reorganisation. The scanner takes the newest trail entry still on the chain as
the fork point, rewinds the trail to it (`Ledger::rewind_trail`), and rescans
from there. A reorganisation deeper than the trail cannot be resumed: the node
exits with status 65, like a data directory it refuses, and a supervisor
re-syncs into a fresh one. On a networked backend (`NullifierDa::MAY_LAG`), a
tip below the whole trail is not that, just a backend behind the node (a
fail-over replica, a reindex): the node waits and retries until the backend
catches up, and exits only when the backend reaches the trail and still matches
none of it. The in-process memory DA cannot lag, so there a chain ending below
the trail is a different chain — a restarted DA behind a persisted data
directory, which grows only when the node's own publisher publishes — and the
node exits 65 at once.

A checkpoint is a synced file replace, so a block that accepted nothing
checkpoints the trail only every `SCAN_TRAIL_LEN` heights. Such a block changes
nothing else, so after a crash the node rescans the blocks since the last
checkpoint, and they re-present nothing the ledger has not already refused.

Rescanning is safe because a bundle scanned a second time changes nothing.
Every sigil in it was accepted the first time, at ledger block `n` with anchor
height `a`, `1 ≤ n − a ≤ A`. At a later block `m`, either `m − n < B` and the
sigil is still in the window, or `m − n ≥ B ≥ A` and its anchor is too old —
which is why nodes refuse `B ≤ A`.

A fresh node records the DA tip as its scan start before any service answers
(`Ledger::start_trail`), seeding the trail with the DA's last `SCAN_TRAIL_LEN`
block hashes so even the first blocks scanned have a fork point, and every
start resumes after the newest trail entry, never at the current tip, so a
block mined while the node was down is still scanned. Making orphaned bundles
available on the new chain is the publisher's job.

A bundle that re-lands is not ingested again, but the publication index
(`/publication`, `/publications`) follows it to its new block. The index lists,
for every scanned block, the sigils the ledger itself accepted
(`Ledger::accepted_root`) under the root they were accepted at: the block's own
root for what it accepted, an older root for what a reorganisation re-landed
there. A bundle the ledger rejected, including one that merely reuses an
accepted nullifier, is not listed and does not move the receipt. Only the
pinned publisher's records can match, but a byte-identical replay of its bundle
by a third party moves the receipt to the replayer's transaction.

Under a root, the index keeps one transaction per bundle, identified by the
nullifiers accepted from it there: each nullifier is accepted once, and every
copy of a bundle lists the same ones. The latest scanned transaction carrying
the bundle wins, so a re-land, a republish in a new transaction (once the DA
no longer knows the old one), or a third party's copy replaces the bundle's
transaction, while the root's other bundles stay listed beside it. A wallet
links the sender's transaction only when a root lists exactly one: the root's
block then accepted sigils from one bundle, and the listed transaction carries
a copy of it — possibly a third party's, never one without the sender's sigil.

## Lifetime uniqueness (range non-inclusion)

The publisher enforces uniqueness only within the **window B**. Full **lifetime**
uniqueness is non-inclusion over the whole range from the account's anchor to
now, where the anchor is the root the account's current key became spendable
under — the spec's `AccountState` field of the same name (`AccountState::anchor`,
"the ledger MMR root in which this account was finalised"). For the genesis key
that is the root the identity binds; for every later
key it is the root the ledger had right after the block the sigil committing
it landed in. **Both ends of a range are roots, and each is located in
history by a proof rather than by a number**: the range carries the anchor
root's newest block commitment, verified as that root's newest leaf
(`BlockCommitment::verify_tip`), and ends at the newest leaf of the root the
tiles are checked under. The account supplies roots rather than an unauthenticated
ordinal as its history bounds; the servers look roots up by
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
advancing `ledger_state` (the spec's `ledgerState`) for root freshness; the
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
and stays B'-bounded. The original implementation notes reported rebuilds of
roughly 0.2 ms/nullifier with SMT work dominating, but did not record the machine
or revision. Measure with `crates/core/examples/snapshot_bench.rs` before making
a performance claim; disk reloads avoid rebuilding the tree.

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
with clients on both. The verifier re-checks every tile; this gives executable
range verification, not a proof of end-to-end protocol soundness. The growing
vector does not fit the intended fixed-size recursive proof interface.

**Consumed client-side by a spend:** `Wallet::verify_lifetime_uniqueness` checks a
`RangeNonInclusionResponse` for the wallet's next nullifier against the wallet's *own*
anchor root and its own known `B` — the anchor is never read out of the
response, which is what stops a server shrinking the range (by opening a later
block, or by stopping short of the tip) to trivialise it. `crates/wallet/src/service.rs`'s
`publish` runs it before every fresh signing, tiles from the vRPC within B' and the
archive beyond, has the validator attest the root the range ends at, and then moves the wallet onto that root so the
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
