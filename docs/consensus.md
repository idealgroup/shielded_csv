# Consensus and proof services

Read for ledger, accumulator, retention, persistence, or proof-serving changes.
See [HTTP routes](../API.md) and the [protocol specification](spec.md).
The history accumulator also has a [design paper](history-accumulator.pdf)
and its [LaTeX source](history-accumulator.tex), which, like the figure
`spec/ledger.png`, describe the accumulator before consensus version 23: an
MMR over the block leaves with a sparse Merkle window and binary sigil trees,
not the 4-ary trees below.

## Consensus state (one accumulator, block-structured)

Maintained per DA block; the demo lives in `crates/core/src/ledger`. Only **nullifier-bearing**
blocks advance the window. `StateRoot(Digest)` (`ledger/mod.rs`) is what the
validator signs — the **history tree**'s root bound to its leaf count, and
nothing else. Every tree is a fixed-depth 4-ary Merkle tree laid out as MORPS
opens it ([MORPS](morps.md#3-trees-and-ledger), `ledger/tree.rs`, [spec](spec.md#trees)), its nodes the proven hash of
their four children ([hashing](protocol.md#hashing)).

The history tree (`History`, depth 16) holds one leaf per nullifier-bearing
block, the proven record

```
history_leaf = H_BLOCK(window_root ‖ sigil_root ‖ height_le64)
```

so it transitively commits to every accepted sigil *and* every historical window
root. Being append-only, any older root is provably a prefix of a newer one by
a prefix proof (`PrefixProof`, the paths of the older count's first free
position in both trees), which is what lets an account move its ledger state
forward, and why the whole state root (not one hand-picked field of it) can be
the value an ID binds. A root is a prefix of itself, by its frontier twice
and the empty leaf; the opening of its newest leaf gives that frontier, as
the newest path's siblings with the leaf appended.

A ledger is the pair `LedgerRef { root, n }` of the tree's raw root and leaf
count; the root a validator signs, and sigils, coins and receipts carry, is

```
StateRoot = H_LEDGER(root ‖ n)
```

(`tree::bound_root`, `StateRoot::of`). The raw root alone does not fix the
count: a fixed-depth tree's empty positions hash the same whether a leaf was
never there, so binding `n` is what fixes the ordinal a proof names
(`BlockCommitment::ordinal`, a path's index) and which leaf is the newest. Every
range, gap and anchor-age rule below reads those ordinals. A proven object
names a ledger by the pair; a node opens a signed root to its pair from its own
history (`Ledger::ledger_ref_of`), and a block's opening names the ledger it is
the newest leaf of (`BlockCommitment::ledger`).

A path has three siblings a level and the tree's full depth, so its size is
fixed whatever the tree holds: 1,536 bytes in the history and 768 in a sigil
tree, with 1,440 more for a window tile's gap path. A sigil's inclusion
response is 2,587 bytes (pinned in `vrpc` tests) and a window tile about 3 KB,
the same for a near-empty ledger as for a full one; binary paths over a full
ledger and full blocks would come to about 1.5 KB.

Three structures hang off that one root:

1. **Per-block sigil tree** (`BlockSigils`, depth 8) — a tree over the block's
   accepted sigils in accepted order, its root in that block's history leaf.
   A published sigil's leaf binds the spec's `(sigil, publisher)` tuple and
   the head of its nullifier's list after the block, in one record; the
   deposit sigil's leaf is its digest and two zero slots:

   ```text
   published = H_PUBL(H_AUTH(d ‖ t) ‖ publisher ‖ head)   // kind 0x46: 0–31, 32–63, 64–95
   deposit   = H_SIGIL(d ‖ 0^32 ‖ 0^32)                    // kind 0x03: 0–31, 32–63, 64–95
   ```

   (`claim::sigil::published_leaf`, `claim::sigil::deposit_leaf`), with
   `d = H_XI(nf ‖ cm(σ) ‖ anchor.root ‖ anchor.n)` the sigil digest, `t` its
   tag, and `head` the head the block leaves on the nullifier's list
   (`H_OCC`), the head the window leaf holds after the block. Every published
   sigil of one nullifier in one block carries the same head. The leaf binds
   no part of the signature, so two valid signatures over one sigil give one
   leaf. A `SigilRecord` holds every component, the head included
   (`SigilRecord::inclusion_leaf`), so a node keeping a block's records
   rebuilds its sigil root from them.

   **An entry's digest is the node's.** `d` is computed by the node from the
   record's own nullifier, commitment and anchor, the anchor opened against
   its own history (`SigilRecord::digest`), and is never read from the wire:
   a published sigil on the wire carries its key, core, anchor, nonce and
   tag, and no `d`. The landing, list and expiry relations rely on this. A
   path is a position's index and three siblings a
   level, so it fixes the sigil's position; the root does not bind the count,
   and positions past it are empty. Answers "was this ever accepted?" →
   **finality**.
2. **Window** (`Window`, depth 15) — an indexed tree of gap leaves
   `H_GAP(key ‖ next)` over the nullifier digests of the last
   `uniqueness_window` (**B**) blocks, in arrival order (a published sigil's
   `nf = H(0x29 ‖ key)`, computed as it is accepted, or a deposit sigil's
   `nf_dep`; each digest is its own key, and the sigil log, its index and every
   lookup are keyed by it too, `Nullifier`): the retained
   blocks' nullifiers inserted into an empty tree, oldest block first. Ingest
   appends a block's nullifiers when no block leaves the window and rebuilds it
   from the retained blocks when one does. Its post-block root is in that
   block's history leaf. Absence is one gap leaf with `key < nf < next`, its
   position free witness, so the build order is invisible to a proof. Answers
   "is this unspent right now?" → **uniqueness** within the window.
3. **History tree** itself — authenticates each block's two roots above at
   that block's **ordinal**. A historical non-inclusion snapshot can be opened
   under the root right after its own block or under any later root, with a
   path generated for the root chosen; a sigil inclusion proof checks only
   against the root right after its block, and keeps verifying under that
   root once the ledger has advanced.

The depths are consensus limits. Ingest accepts into a block at most as many
sigils as the sigil tree has positions (`4^8`) and the window has room for once
the leaving block is removed (`4^15 − 2` keys in all), and no block once the
history holds `4^16 − 1` leaves; a sigil past them is refused. A
validator-sequenced block also holds at most 65,535 sigils.

Verifiers reach these trees, and an account's coin trees, by role, through
the accumulator traits (`ledger/accumulator.rs`): `History`, `Window`,
`BlockSigils`, `PendingCoins`, `Finalisations` and `ReceivedCoins`. Each role
is an alias of the tree serving it (`CountedTree<D>`, `IndexedTree<D>`,
`Tree<D>`) and names its proof types through the traits (`HistoryOpening`,
`HistoryExtension`, `WindowAbsence`, `SigilOpening`, `PendingOpening`,
`PendingFrontier`, `FinalisationOpening`, `FinalisationsFrontier`,
`ReceivedAbsence`). Verifier-side methods take roots and proofs, never a tree:
inclusion with the index read from the proof (`verify_inclusion_at`, and
`verify_tip_inclusion` for the newest leaf), a prefix between roots
(`verified_extension`, or `verify_consistency` without the count), absence
(`verify_non_inclusion`), and the root after an insert given an insertion
proof (`root_after_insert`). Counted inclusion and prefix checks require each
count to leave at least one free position. A counted tree's frontier appends and
gives its root itself (`Frontier::append`, `Frontier::root`). The relations, the
account state and the wallet name the role, so swapping a tree changes an alias.

An inclusion proof is therefore two levels (`ledger::SigilInclusion`, which
`vrpc::InclusionResponse`, the one inclusion response type the `Claim` seam
also names, carries with the root it is served under): a
path from the sigil's leaf to its block's `sigil_root`, then the block's
`BlockCommitment` — height, ordinal, both roots, and a history path. The path
is bound at that ordinal and the block must be the newest leaf under the root
(`BlockCommitment::newest`, `History::verify_tip_inclusion`), so
the proof verifies only under the root right after its block. It attests *which transition*
landed, *who submitted it*, and *in which block* — the last of which is what the
account-chain PCD needs and a flat all-sigils tree cannot express.

A current-window non-inclusion proof is just a tip-anchored historical one, so
both share the `HistoricalNonInclusion` type. Every history tree starts with a
**genesis leaf** at ordinal 0 (`ledger::genesis_leaf`: height 0, the empty
window's root and, where a block has its sigil root, the
[network's identity](#network-identity) — a synthetic block with no sigils),
so every root, the very first included, has a newest leaf to anchor a proof
at. `StateRoot::genesis_of(network)` is that first root, and
`LedgerRef::genesis_of(network)` its pair, a constant of the network that each
of its nodes and wallets computes from its configuration; no other network has
it. The all-zero `StateRoot::empty()` is never a ledger root and survives only
as the "untimed" sentinel on a coin that has not been finalised.

A ledger configured with a **genesis deposit** (`LedgerConfig::genesis_deposit`,
`[genesis_deposit] recipient, amount`; the spec's
[genesis deposit](spec.md#genesis-deposit)) leads block 1 with the deposit
sigil (`GenesisDeposit::record`, `Ledger::block_one_deposit`), anchored at
the genesis ledger, its nullifier `nf_dep(ℓ₀)` entering the window like any
other. Under validator sequencing block 1 is the deposit alone, at ordinal
and height 1, seeded right after the genesis leaf (`Ledger::seed_genesis`),
and published sigils start in block 2. Under L1 sequencing block 1 is the
first DA block the ledger scans, sigils or none: the deposit first, then
that block's accepted sigils. So it is where the network started, which is
the network's to fix once, like `B`: a node launching the network with no
`scan_start_height` starts at the DA tip, and its first scanned block is
block 1; a node joining it is given block 1's DA height as its
`scan_start_height` and builds the same block. Every node builds the
deposit from its own configuration, so no DA payload or carried block holds
it. The deposit
is not in the [network identity](#network-identity); a node configured with
another computes another block 1 and so other roots, refuses the validator's
blocks (their signed roots do not match), and refuses a data directory
written under another (the sidecar records it). Its record has no publisher
(`SigilRecord::publisher` is `None`) and a zero tag and head, and inclusion lookups
serve it by its nullifier.

Node shapes differ along exactly one axis, which `ledger/state.rs` makes
type-level. Every `Ledger` owns the same `WindowState` (the window and the
history tree), so **all shapes sign identical roots**. The `SigilStore` parameter decides
only whether a node can *serve* sigil inclusion proofs: `Pruned` keeps no sigil
records; `Archival` keeps the block-structured **sigil log**
(`ledger/sigil_log.rs`, fixed-width records plus block boundaries so per-block
trees are rebuildable) and so gains `Ledger::prove_nullifier_inclusion`. Asking a
pruned ledger for an inclusion proof is a compile error, not a runtime `None`.
The log keeps an in-memory index of where each nullifier first landed, built
from the records when the log is opened and never written to disk, so the
lookup behind an inclusion proof reads one record: a wallet asking for a sigil
that has not landed, the usual case while it waits, reads none. The index
costs about 40 bytes and the map's overhead per distinct nullifier.
Every shape likewise keeps an in-memory index from each root its history has
had to the leaf count it had it at, which is how a client addresses history
by root. `Ledger::open` builds it as the last step of restoring the history,
one root computed per leaf, so a restart pays that pass before the node
serves anything and no request does.
The two shapes' on-disk checkpoints are not interchangeable; the sidecar carries
a format version and `Ledger::open` refuses a directory written by another shape
or an incompatible version. `glass node` exits with status 65 when it refuses
its data directory this way, so a supervisor can tell "re-sync into a fresh
directory" from other startup failures. The main demo's deploy does not
re-sync: it fails with the data in place, and starts a network anew only
under a new network identity (`deploy/install-node.sh`).

A directory with no checkpoint (no `state.bin`) is the other case: `glass
node` starts a new ledger there, at the DA tip or at `scan_start_height`.
For a network wallets already hold coins on, that is wrong. The new ledger
passes their network check, since the genesis deposit and block 1's DA
height are not in the [network identity](#network-identity), yet holds none
of their coins.

A node configured with `ledger_start_permit = "<file>"` therefore starts a
new ledger only when that file holds the network's nonce (64 lower-case hex
digits). Otherwise it writes nothing and exits with status 77, which a
re-sync into a fresh directory does not cure: that directory has no
checkpoint either. The check reads the sidecar of the one directory the node
opens its ledger in (the first `data_dir` of `[archive]`, `[vrpc]`,
`[publisher]`; `ledger::checkpoint_exists`) before anything is written
there. That read only decides; the open enforces. A node that found a
checkpoint opens its ledger with `Ledger::open_resuming` (or
`Archive::open_resuming`), which requires the checkpoint from its own read
of the sidecar and creates nothing without it, and the node opens its ledger
before any other file of its own in the directory. A ledger lost between the
decision and the open therefore exits 77 too. (A publisher on a Bitcoin DA
creates its empty `da-publications.json` before the ledger is opened; it
holds no checkpoint, so it changes none of this.)

Under a permit, the node writes the new ledger's first checkpoint, then
removes the file and syncs its directory, all before it publishes or serves.
A permit is used once, so a later loss of the ledger is refused instead of
started over. A permit found beside a checkpointed ledger, left by a crash
between the checkpoint and its removal, is removed at start-up; one that
cannot be removed stops the node (status 1), so none stays valid under a
serving node. The key needs a `data_dir`. Unset, as on development and test
nodes and on a staging node just after a reset, a directory without a
checkpoint starts a new ledger as before. Every ordinary staging upgrade
sets the key and supplies no permit (`deploy/staging/preserve-network.py`),
so an upgraded staging node is guarded. Under the key, a node whose directory was set aside after a
status-65 refusal starts with no checkpoint too, so that re-sync needs a
permit as well.

A disk-backed ledger keeps the history tree's complete nodes in completion
order (`history/`), the archival sigil
log (`sigils`, `sigil_blocks`), and the retained blocks (`blocks.<n>.log`,
`ledger/block_log.rs`) in append-only files, and the small sidecar
(`state.bin`) checkpoints how far to keep each, with the scan trail. Every
append is synced before the sidecar that covers it is atomically replaced,
and `Ledger::open` truncates each file back to its checkpoint, so a crash
reopens at the last checkpoint and the scan re-ingests what was cut. A
checkpoint therefore writes the trail and counts, not the retained history.
An append that cannot be written (a full disk, an I/O error) panics inside
the ledger, which has no error to return from the middle of a block. In
`glass node` any panic ends the process with status 101
(`cli::exit_on_panic`), so the failed append is a crash like any other: the
supervisor restarts the node and open cuts the files back. Without that the
loop that appended would end alone, leaving the ledger's lock poisoned and
the HTTP servers answering `/health` over a node that no longer scans.
Every backing file must already contain the checkpointed prefix. A missing or
short history or sigil file, inconsistent history counts, or invalid sigil-block
boundaries makes open refuse the directory for re-sync; restore never pads a
short file with zero records. Extra bytes after a valid checkpoint are still
discarded as an uncommitted crash tail.
Blocks that leave retention stay in the block log as a counted prefix until
they outweigh the retained blocks; then the retained blocks are written to
the next `blocks.<n+1>.log`, synced, the sidecar switched to it, and only
then the old file removed. Open removes whichever of the two a crash left
behind. An unbounded-retention archive never drops a block, so it never
rewrites the log. This layout is sidecar format 31; a directory written in an
earlier format is refused like any other and re-synced, not migrated.
The saved consensus is checked before opening the backing files, so
incompatible root encodings are refused independently of the layout version.
The window itself is not stored: open rebuilds it from the retained blocks.

A window snapshot is the window's nullifier digests in arrival order, and a
load rebuilds the tree from them (about `4/3` of a hash a nullifier). A
snapshot holding a repeated key or more than the window's capacity is treated
as a cache miss: proof serving rebuilds from retained history when available,
otherwise the proof is unavailable. The rebuilt root is still authenticated
against the recorded history leaf.

A **scan cursor** (`Cursor`) records the last DA block scanned: its L1 height
and block hash. Scanning resumes at the next height after restart; comparing the
saved hash with the DA chain detects a reorganisation. This position is separate
from an L2 block's ordinal, which counts leaves in the ledger history tree.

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

- **A** (`max_anchor_age`) — anchor freshness. A sigil names its anchor by
  leaf count. `Ledger::ingest_block` rejects a sigil whose count is not that
  of one of the last A roots of its own history, checking its signature over
  its own root at that count, and
  the publisher refuses one whose anchor would age out before its bundle lands.
- **B** (`uniqueness_window`) — the uniqueness window. Ingest accepts every
  distinct pair `(d, t)` under a nullifier and links them onto that
  nullifier's list. It suppresses an exact repeat of a pair accepted in
  blocks `(n − B, n]`, earlier in the same block included: it checks a
  candidate block against the window minus the block that would leave the
  window with it (`Ledger::is_repeat`, which the publisher applies ahead of
  time), and expires that block before applying the new one. A nullifier
  with no entry in the last `B` blocks leaves the window, and its next
  entry's list starts again from the empty head
  ([MAC sigils](shielded-csv-sigil-mac.md) §4).
- **B' = `retention` ≥ B** — how many recent nullifier-bearing blocks a node
  keeps in full; the history tree is always kept whole. What a server can *serve*
  follows from this. Retention does **not** change the root, but it cannot fall
  below `B`: expiry reads each block leaving the window back from the retained
  blocks. `B' = B` is valid and is what a node without a vRPC or archive
  runs; each block beyond `B` lets a vRPC rebuild a window one block further
  back, and only the tip window is servable at `B' = B`. The node refuses a
  `[vrpc] retention` below `B` at startup. This minimum is local to a node's
  storage, not a rule peers must agree on. Beside an enabled `[archive]` the
  shared ledger keeps every block and `[vrpc] retention` is not used; the node
  warns at startup when it is set there, as it does for
  `[validator] block_time_ms` under L1 sequencing.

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
  at `n'` after a DA reorganisation (see below) is suppressed as a repeat
  while `n' − n < B` and refused as stale once `n' − a > A`. With `n − a ≥ 1` the two cover
  every `n'` exactly when `A ≤ B`.
- **Ratchetability.** Prepare requires the account caught up, and the
  wallet signs its sigil at the account anchor, at height `t`, through which
  its Exclude steps proved the key's list. Ingest admits the sigil in block
  `n` only if `1 ≤ n − t ≤ A`. A coin's check and the ratchet relation both
  run the publication check, which requires `1 ≤ n − t ≤ B`. If `A > B` were
  allowed, a sigil landing with `B < n − t ≤ A` would fail both. Using a later
  anchor would require catching up again, signing a different sigil and
  proving that sigil's publication, subject to the
  [replacement rules](spec.md#signing-and-retries).

Both upper bounds are inclusive: `n − t = A` passes ingest and `n − t = B`
passes the publication check (`relations/landing.rs`).

The exclusion range covers the account anchor's newest leaf through the sigil's
signed anchor, inclusive. For an account bound to the genesis root, the range
starts at the genesis leaf. Other sigils under the same key may land in the
blocks between the range end and block `n`: the list head the sigil's leaf
carries links every entry under the key since the range end, and the
account proves each entry before its own not its own (Disprove) or its own
first ([MAC sigils](shielded-csv-sigil-mac.md) §§4, 6.3).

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
  logged block the ledger lacks is applied again. The logged block keeps each
  sigil's full signature, which no batch aggregate establishes, so the node
  checks every signature when it reads a block from the log and refuses a log
  that holds an invalid one, and the ledger applies a logged block only
  through `Ledger::apply_block`, which checks every signature again. Under
  this mode the validator is the publisher: there is no separate publisher
  key, the ledger leaves (the `(sigil, publisher)` leaf, the stored sigil
  records and the inclusion proofs, all in their unchanged formats) hold the
  validator's 32-byte service ID (`PublisherId`), and the receipt is the
  validator's (`ValidatorKey::receipt`, [receipts](#receipts)), so a node
  that publishes must run the validator. `[publisher] secret` and
  `[publisher] pubkey` are not read there.

  Blocks reach the DA layer afterwards in **batches**
  (`crates/core/src/ledger/batch.rs`). The flush loop checks every
  `[publisher] interval` seconds (five in the shipped configs). It packs consecutive unposted
  blocks into as many batches as needed, each at most 360,000 bytes. One
  flush sends those batches in ordinal order while earlier batches can still
  be awaiting confirmation. A lost batch is posted again byte for byte.
  Staging uses `da_publish = "witness"`. A commit transaction and a reveal
  transaction carry each batch in the reveal's witness. On a Bitcoin Core
  (RPC) backend a batch whose reveal waits too long can have its fee raised
  (`[publisher] fee_bump_blocks`, below): the new reveal carries the same
  batch bytes, so ingestion sees the same batch whichever reveal lands, and
  only one of them can. Staging runs on Mutinynet through esplora, which
  neither estimates fees nor raises them. Under validator
  sequencing `Ledger::ingest_block` reads payloads as batches and ignores bundles. A
  batch holds one BIP 458 aggregate response over every sigil of every block
  it carries, and ingest verifies it first: if it fails, the whole batch is
  rejected, every sigil in it counted as rejected and no block applied or
  deferred. Otherwise it replays the batch's blocks in ordinal order,
  skipping one it already has. A batch carries each block as its body (its
  sigils' anchor groups, without a response, which the batch holds), the root
  after the block, and the validator's signature over the block (see
  [batches](protocol.md#batches)). Under this mode the publisher is the
  validator: there is no separate publisher key or signature, the validator's
  signature is the only one over a block, and the ledger leaves attribute
  every sigil to the validator's service ID. That signature is the
  validator's service signature ([the validator key](#the-validator-key))
  over the network identity (which includes the consensus version and, under
  this mode, the validator key), the block's ordinal, its body and its root.
  The node knows the identity and the rest travels with the block, so
  the node checks it as it reads the block, against the pinned validator
  (`LedgerConfig::validator`, `[validator] service_key`). It also refuses a block
  whose body is out of its unique order or that holds a sigil the rules
  reject. A block's account signatures are covered by its batch's
  aggregate alone, so they can be checked only with the whole batch, and a
  batch counts only if the pinned validator signed every block in it. The
  aggregate reads each sigil's root at its anchor count from the ledger, else
  from the root a block of the batch reached; a batch whose first block is
  ahead of the ledger, with a count neither has reached, is deferred on its
  blocks' signatures alone and its aggregate checked when it is replayed.
  Blocks can be regrouped into another batch by anyone who has their full
  signatures, which the validator's node serves at `/block/{ordinal}` and a
  batch of one sigil shows by itself; the validator's signature binds each
  block's contents and ordinal whichever batch carries it. Once a batch
  passes these checks its blocks are taken one at a time: a later block that
  fails does not undo an earlier one. For each block it then computes the resulting root before appending
  anything, and rejects the block unless that is the root the validator
  signed. A rejected body leaves the ledger unchanged and does not stop the
  scan. The signature authenticates one body at one ordinal: copied onto
  another, it verifies for nothing.

  Blocks that arrive before their predecessors record their earliest DA source,
  without retaining candidate bodies in an acceptance cache. Their root cannot
  be computed yet, but the validator's signature and its batch's aggregate
  can be checked, and a block is deferred only if both verify. Only the DA
  source is recorded, so when the replay reaches it the batch is decoded and
  its aggregate verified again. The ordinal a batch states is therefore
  the validator's word, not the poster's. The DA layer is open: were the
  ordinal not signed, anyone could copy a block off the chain into a batch of
  their own under an ordinal the ledger never reaches. That copy would pass
  every check available before its turn, be deferred, be deferred again on
  each replay, and force a replay from its DA height after every later block,
  with no end. Signed for its ordinal, the copy is rejected when it is read
  and nothing is recorded. What can still be deferred is a block the
  validator itself signed for a later ordinal, which waits for its
  predecessors as intended; a validator that signs an ordinal it never
  reaches stalls its own followers, as one that stops posting does. Eligible blocks
  are checked in payload order for the entire DA block before a deferred-source
  replay begins. A restart can trigger an extra scan pass but cannot put a
  cached candidate ahead of a later eligible candidate. This rule makes honest
  followers of the same DA history agree even when the validator signs two
  alternatives at an ordinal. Deferred source and replay bounds are checkpointed
  with the scan cursor in the sidecar.

  On the validator's node the explorer reads the blocks from the publisher's
  record rather than the DA layer, and labels each `sequenced`, `posted` or
  `l1_confirmed` ([explorer API](../API.md#explorer)); a node that only scans
  lists the blocks it has scanned back. The staging site's node,
  [`deploy/staging/glass_coins.toml`](../deploy/staging/glass_coins.toml),
  runs this mode on a network of its own, on another host than the
  L1-sequenced demo.

The mode and the pinned validator are part of a data directory's identity,
like the consensus and the publisher.

### Publisher admission

`Publisher::submit` answers `POST /tx` in both modes. It admits a sigil only
if consensus would accept it in the next block and it can still be accepted
when its turn comes, and then signs the receipt. The checks run in this
order, and the first that fails is the answer
([`POST /tx`](../API.md#publisher)):

1. **Anchor known, signature.** A count this ledger has not reached is
   `behind`; the signature is then checked over this ledger's own root at
   that count, and an invalid one, as of a sigil signed over another
   history, is refused.
2. **Landed.** If a block of the current uniqueness window, the last `B`
   blocks, accepted exactly this sigil, the answer is `in-ledger`
   (`SubmitError::Landed`), whatever the anchor's age and whatever is held
   under the key. A wallet resending a sigil whose first answer was lost thus
   learns that it landed, and is not sent to prove a published sigil dead.
   The current window reaches one block further back than
   `Ledger::is_repeat`, which answers for the next block and leaves out the
   oldest of the `B`, so the answer holds through the last block that still
   has the sigil, even with `A = B = 1`. Once that block has left the window
   the ledger no longer holds the pair, and the later checks answer. The lookup runs under the publisher and ledger locks, so it is
   bounded: only when the window holds the nullifier, it reads the records of
   the at most `A` blocks the sigil's anchor lets it be in
   (`Ledger::accepted_between`), and builds no proof.
3. **The same pair held**, queued or in flight (in a signed L1 bundle the
   ledger has not ingested). A held sigil is *live* until it is *dead*: its
   anchor count is one this ledger reached and its root there is no longer
   among its last `A`. That is final, since roots only age and the ledger
   never rolls back, so no order in which the outstanding bundles land can
   make consensus accept a dead sigil. A held sigil whose anchor count the
   ledger has not reached is live: a ledger still catching up, as after a
   rebuild, may not have reached it. A live held sigil of the same pair
   under the same key, sent again, gets its receipt again. A different pair
   under the same key is admitted beside it, as consensus admits it. Dead
   sigils are passed over and no longer answered with a receipt.
4. **Repeat.** A pair the next block would suppress as a repeat
   (`Ledger::is_repeat`), landed in a block step 2 did not read, is
   `in-ledger` (`SubmitError::Landed`).
5. **Anchor fresh.** One older than the last `A` roots is `stale`.
6. **Capacity.** The ephemeral history budget, the admission bound (the
   blocks that can land ahead of it must leave its anchor among the last `A`)
   and `max_queue`. Only what can still reach the ledger is counted: the
   live queued sigils, and the bundles in flight that hold at least one
   sigil that is not dead. A bundle dead throughout appends no block when it
   lands.

A refusal changes nothing. Queued sigils leave the queue, and its file, with
the block that leaves them dead: when the publisher ingests a scanned block,
when it sequences one, and at startup. The queue, and `/pending`, therefore
hold only receipts that can still be kept, and a queue left past the
admission bound by a restart with a smaller `max_bundle_size` is not
published as bundles consensus would refuse whole. On a node whose shared
ledger another service advanced, the same is done before the next L1 bundle
is signed or block sequenced, and an admission drops every dead sigil from
the queue, the one the new sigil replaces among them, in the queue-file
write that adds it.

A dead sigil in flight stays where it is: its bundle is
signed and logged, its aggregate covers that sigil, and the bundle is still
published again byte for byte until a copy lands. Consensus then refuses that
one sigil for its anchor and judges the rest of the bundle as usual, and the
replacement, in a later bundle, lands before or after it. While both are
outstanding `/pending` lists the nullifier under two bundles, told apart by
each bundle's `id`, and names the dead sigils of a bundle in its `expired`,
so that a reader counts as pending only what can still land. It gives the
location of an expired nullifier's landed replacement to every reader
(`landed`), so that no wallet has to name such a key to the server. The
replacement is the first sigil under the nullifier that a block at or after
the newest expired anchor listed for it accepted, by ledger ordinal, and its
carrier is the one the publication index holds under the root after that
block. The publication index keeps, by nullifier, every root a sigil under
it was accepted under, as its scan verified against the ledger. A lookup
checks the indexed roots for that key against the current ledger history.
It can find a replacement after it leaves the uniqueness window. If a DA
reorganisation removes its last carrier, the index retains the acceptance
root and omits the location until it verifies another carrier of that root
and key. A replacement can land at a DA height at or below its anchor's
block after a reorganisation. A later carrier of an earlier use of the key
still refers to the earlier acceptance.

A bundle that is dead throughout and gave the ledger nothing is watched and
retried like any other, but a DA backend that cannot say whether it has the
bundle, or refuses it, as one that takes the smaller replacement and not the
larger carrier, does not end the flush: the round logs the failure, sends
the bundles behind it and tries the dead one again next time. Every other
watched payload ends the round on either failure. One with a live sigil
does, since later bundles must not overtake a receipt it could not protect.
So does one a block accepted a sigil of, however old its anchors, when a DA
reorganisation has disconnected it: a node rebuilding the ledger needs it
back ahead of the bundles that build on it, and the DA height it lands at is
committed in the block's history leaf. That a bundle gave nothing must be
certain (`Publisher::is_dead_payload`). When a block accepts a sigil of the
bundle, the publisher logs so (`accepted` on an `ingested` event, the ledger
root after that block), at its first ingestion or at a later copy's, since a
first copy refused for a time, its anchor not reached yet or its key spent
until the window passed, can be followed by one accepted. A record under a
root the ledger lacks, another history's, as after a ledger rebuild, counts
for nothing, and a copy the current ledger accepts is recorded again; and a bundle with that record
never counts as having given nothing while the ledger has the root, however
much it has pruned since. Otherwise it may have logged that the ledger
refused the bundle whole for good (`refused`, the root after that block):
no acceptance is on record, every anchor had expired at that root, and no
block in which a sigil of it could have landed accepted one. If an earlier spend leaves the uniqueness window while the
anchor is still fresh, a later copy can land, and a ledger catching up after
a rebuild can accept a later copy once it reaches an unknown anchor, so
neither refusal is recorded. The record counts only while the ledger's
history holds its root. Without either, the publisher checks every block in
which a sigil could have landed (`Ledger::accepted_none_between`), for a
bundle in flight too; when the ledger has pruned some of them, a bundle in
flight, never ingested since it was signed, has given nothing. A
reorganisation rewinds the scan cursor, possibly below the landing an
accepted bundle was ingested from, while the ledger keeps the block, and
startup then puts the bundle back in flight; signing the same bytes again
puts it in flight too. Either way it keeps its acceptance on record, so its
retry keeps its priority.
The publication check that
keeps a new bundle from ageing out an outstanding receipt ignores dead
sigils, which have nothing left to lose, so a dead bundle does not hold back
the bundle that carries the replacement. At startup the queue keeps a sigil
that differs from the outstanding one under its nullifier, which can only be
such a replacement. The queue format is unchanged, and the log's two
additions, the optional `refused` and `accepted` on `ingested`, are ignored
by a release that does not know them and absent from older logs, whose
bundles are judged by the ledger's retained blocks alone. The derived index is
format 8, which a node rebuilds from the log on startup. A release from
before replacements reads such a queue differently, however: see the
downgrade note under
[sequencer recovery](#sequencer-recovery-indexing-and-service-limits).

Under validator sequencing nothing is in flight: a block is in the ledger
once it is sequenced. A queued sigil dies there when more blocks are
sequenced ahead of it than its receipt allowed for, as after a restart with a
smaller `max_bundle_size`.

A dead sigil's receipt was a promise the publisher did not keep. Admitting
the replacement breaks no second promise: the replacement can land only in a
block more than `A` after the dead sigil's anchor, outside the blocks in
which a different sigil under the key would show a broken receipt.

### Consensus version

A network's rules are its `Consensus` (`crates/core/src/parameters.rs`):
`CONSENSUS_VERSION`, which any change to a hash preimage, wire or persistence
format, ingest rule or relation bumps, together with its `A`, `B` and
sequencing mode. Two parties agree on which sigils the ledger accepts, and so
on every root, only if all four match. On chain, networks are kept apart by the DA txid marker
(`marker`): a node scans only transactions whose txid starts with it. The
configured optional replay origin (`scan_start_height`) is node-only DA
identity: changing which publications are scanned can change the ledger
history. Nodes record it with their data directory; wallets rely on their
pinned validator rather than configuring the scan origin.

### The validator key

The validator signs with one stateful hash-based **service key**
(`glass_core::xmss`, height 32; idealgroup/shielded_csv#318, "Service
key"): a 49-byte public key, 1,637-byte signatures, and a 32-byte service ID
`H(0x3b ‖ service_key)` that the ledger and the network identity name. Its
active leaves `[start, end)` are whole bottom subtrees of 2^16 leaves, and
`Duties::of` splits them among the key's three duties: roots sign in the
first quarter, blocks in the second, receipts in the second half. Each duty
has its own signer and its own durable leaf store (`roots.leaves`,
`blocks.leaves`, `receipts.leaves` in `[validator] data_dir`), so one duty
running out never stops another. The secret key lives in its own file
(`[validator] service_key_file`, mode 0600), written offline by `glass node keygen`
from a seed and the leaf range, which prints the public key for
`[validator] service_key`.

**Leaf budget.** A leaf signs one message, once: a store reserves a leaf,
durably, before its signature leaves the signer, and never reserves a leaf
twice, a restart included (a torn record burns its leaf). Each store keys a
leaf by a slot that holds one message: a root's is its leaf count under the
network (`H(ROOT_MESSAGE ‖ network ‖ count_le)`), a block's is its ordinal
under the network (`H(BLOCK_MESSAGE ‖ network ‖ ordinal_le)`), a receipt's
is its message. The same message at its slot is answered with its
signature again and takes no leaf; another message at a taken slot is
refused (`SignError::Taken`). Running out is `SignError::Exhausted` for that
duty alone.

**One history a network.** Beside `roots.leaves`, `roots.checkpoints`
(`GLXCKPT1`) holds the root duty's checkpoint on each network: the leaf
count and root digest of the latest root it has allowed. A root is attested
only by a ledger that has the checkpoint's root at its count. The root's
leaf is reserved next, which refuses an exhausted range or a taken slot;
then a later root moves the checkpoint, synced, and only then is the
signature made (`ValidatorKey::attest`). So every root the key signs on a
network lies on one history. The checkpoint is a root that history had,
with its leaf reserved: should the signature then fail, the checkpoint has
already moved, and a retry signs that same leaf. A ledger rebuilt after a
reorganisation deeper than its scan trail, which parts from that history,
gets no signature at any count (`RootError::Forked`, HTTP 409, and one line
in the node's log, at the first refusal) until the node follows the signed
history again. A ledger that has not yet reached the checkpoint's count is
`RootError::Behind` (HTTP 503), which clears as it catches up. A checkpoint
write that fails leaves the file's tail uncertain, so no later root moves
the checkpoint until the node restarts: each is HTTP 503, and the node logs
the failure once.

**Bottom subtrees.** Signing at a leaf needs its bottom subtree's 2^16
one-time leaves, about a minute to build. The three duties' signers are
handles on one key and share its subtrees (`ServiceSecretKey::share`): a
subtree is built once, however many duties sign in it at the same time,
and the key holds the six it used last (`xmss::SUBTREES`, about 4 MiB each).
The node caches them in `[validator] data_dir` as `subtree-<index>`
(`"GLXSUBT1" ‖ index_le64 ‖ leaves[2^16][31]`, 2,031,632 bytes), written
whole or not at all (a synced temporary file renamed). The leaves are hashes
of one-time public keys, public values that signatures reveal as siblings,
so the cache is not secret. At startup the node loads the files of the
subtrees its duties sign in next, each only once its levels rebuilt from
the leaves reach the key's own node for that subtree: a torn, corrupt or
foreign file is not loaded, and is built and written over. A thread then
checks every 10 s for a subtree a duty will reach and the cache lacks,
builds it and writes it: a duty's next leaf's subtree, and the following
one inside its range once the duty is in its current subtree's second
half, so crossing into it does not stall as long as the duty takes more
than about 70 s to sign through 32,768 leaves. `glass node keygen
--data-dir <[validator] data_dir>` leaves each duty's first subtree there,
so even the node's first signatures build nothing. A key file installed
without its cache costs one build on
the node's first start, shared by the duties and written for every later
start. Files of subtrees no duty signs in again may be deleted.

Measured on an Apple M1 Max, release build, one bottom subtree `[0, 65536)`
(all three duties in subtree 0): `glass node keygen --data-dir` 62.6 s at
load average 26 falling to 13 (peak memory footprint 8.4 MiB; a 106-byte
key file, mode 0600, and a 2.0 MB `subtree-0`). Then a validator restarted
from that key file and data directory, in-process (read the key file, open
the leaf stores, load and check the cache), at load average 11 to 12: start
13–33 ms, then its first root signature 5–16 ms, first block 4–6 ms and
first receipt 4–6 ms. With the cache file removed, or one byte of it
flipped, the first root took 61.3 s and 61.8 s (the one build, shared with
the cache thread), the first block and receipt right after it 15–17 ms
and 6–8 ms, and the next restart was again 14 ms and milliseconds.

**Operating the key.** Generate it offline, on the machine that will run
the validator or one that hands over only the key file: `GLASS_SERVICE_SEED`
(or `--seed`) is read once, and the key file is the only copy of the key
that the node needs, so keep the seed nowhere. Keep the file mode 0600,
owned by the node's user, outside any directory a deploy resets or moves
aside, and keep `[validator] data_dir` beside it on the same machine. Never
copy a key file together with its leaf files, or the key file alone, to a
second machine: two signers of one key sign different messages at the same
leaf, which is what lets anyone forge under it. A restored backup of the
leaf files is a second machine in time: never sign from one older than the
last signature. Each duty spends its own range: when the roots quarter is
used up the validator attests no more roots (wallets cannot verify proofs);
when the blocks quarter is, it sequences no more blocks; when the receipts
half is, `POST /tx` answers `503 no-receipt` and admits nothing. Under L1
sequencing a new key is a trust update for every wallet
([wallet](wallet.md#rotating-the-validator-key)); under validator
sequencing the network identity names the key, so its active range is the
network's lifetime: one subtree gives 16,384 blocks (a block is sequenced
only when sigils are queued; a network never idle spends them in about 9
hours at `T_L2` = 2 s), 16,384 attested roots and 32,768 receipts, and a key
over `n` subtrees `n` times that, at about a minute of keygen each.

**The used marker.** Before the node first opens a key's leaf stores it
writes `<service_key_file>.used` (`GLXUSED2`, synced with its directory)
beside the key file, in a directory other than `[validator] data_dir`
(`glass_node::validator::key_file_stores`). Once it exists, a missing
`roots.leaves`, `blocks.leaves`, `receipts.leaves` or `roots.checkpoints`
refuses the start, naming the file, and is never created: the key has
signed, and a fresh store would sign its used leaves again, or a fresh
checkpoint file a second history. A marker of `GLXUSED1`, written before
checkpoints, has `roots.checkpoints` created once and is then rewritten as
`GLXUSED2`. A marker the node cannot write
refuses the start too. The marker holds nothing secret and travels with the
key file, not the stores. A refusal means the stores must be put back as
they were; deleting the marker to get past it is only for a key being
retired. It does not catch a store rolled back to an older copy, which has
all three files. `deploy/check-validator-key.py` checks the same before a
deploy.

**The block check.** Under validator sequencing, once the node has caught
up with the DA layer at startup and before it sequences, it refuses to
start if the ledger's last block from the first signed ordinal on (every
one this key's: the network identity names the key) has no record at its
slot `H(BLOCK_MESSAGE ‖ network ‖ ordinal_le)` in `blocks.leaves`
(`Publisher::check_block_store`, through `ValidatorKey::holds_block`, which
reserves no leaf). An honest store is never behind: the record is synced
before its block is signed. The last block alone is checked, since nothing
is signed before the check. It catches a block store restored from a copy
older than the last block the DA carries. It does not catch blocks signed
but not yet published when the copy was taken, the root and receipt
stores, which have no outside record, or the key file running on two
hosts.

**Block signature.** Under validator sequencing a block's signature is the
service signature over `block_digest(network, ordinal, body, root)`
(`crates/core/src/validator.rs`), verified by `verify_block`. One block an
ordinal: the block signed there is signed again with the same bytes, after a
restart too, and a different block at that ordinal is refused. A signed
block adds 1,637 bytes in place of 64: 1,679 bytes of overhead logged, 1,673
carried in a batch, so a block of `MAX_BUNDLE_SIGILS` still fits one batch
(243,713 of 360,000 bytes).

### Receipts

Under L1 sequencing a receipt is the publisher's BIP340 signature over the
sigil (`Receipt::L1`, `PublisherKey::receipt`). Under validator sequencing it
is the validator's service signature over
`xmss::receipt_digest(service_id, d, t)` (`Receipt::Validator`,
`ValidatorKey::receipt`, verified by `validator::verify_receipt`), where `d`
is the sigil's digest at its anchor's ledger and `t` its 16-byte tag. The two are
distinct types, chosen by `Publisher::receipt` and checked by
`ReceiptKey::verify`; a receipt of one mode never verifies under the other's
key. Several pairs `(d, t)` may be receipted under one nullifier; the same
pair again is the same receipt and takes no leaf. `POST /tx` answers the
receipt's bytes, 64 or 1,637, under the route's submission limit, and a
validator out of receipt leaves refuses with `no-receipt` (`503`), queueing
nothing, while blocks and roots still sign.

### Network identity

One history under those rules is named by its `NetworkId`
(`crates/core/src/parameters.rs`; **protocol format**):

```
network = H(0x2c ‖ version_le32 ‖ A_le32 ‖ B_le32 ‖ sequencing
                 ‖ len(marker)_le32 ‖ marker
                 ‖ publisher ‖ sequencer ‖ nonce ‖ proof_system)
```

`sequencing` is one byte, `0` for L1 and `1` for validator. `nonce` is the
network's 32-byte nonce (`Consensus::nonce`, the config's `nonce`, hex; the
zero nonce when unset), which a new chain draws at random when its config is
written (`openssl rand -hex 32`), so that two chains of the same rules,
marker and keys are distinct networks with distinct genesis ledgers.
`proof_system` is the network's proof system (`Consensus::proof_system`):
`0x00` for Mock's proofs, or `0x01` and MORPS's 32-byte family key (the
config's `morps_key`, hex; [morps](morps.md) §8). `marker` is the DA
marker as configured, length-prefixed UTF-8. `publisher` is
the pinned publisher: `0x01` and its 32-byte key, or the single byte `0x00`
for a ledger that pins none, which only tests run. Under validator sequencing
the publisher is the validator, so the slot holds `0x01` and the validator's
32-byte service ID, `H(0x3b ‖ service_key)` over its 49-byte service key,
the preimage keeping its shape and `NetworkId::derive` its one derivation. The pinned key decides
which bundles count, so two deployments alike in everything else but pinning
different publishers build different histories; without the key in the
identity they would share a genesis root, and a root the validator signed for
one would pass for a root of the other. `sequencer` is encoded the same way:
under validator sequencing it is the pinned validator, which orders the
blocks, since two ledgers pinning different validators take different signed
blocks, `0x01` and its service ID as in `publisher`; under L1 sequencing it
is always `0x00`, the validator ordering
nothing there. So the two modes treat a new validator key differently. Under
L1 sequencing it leaves the identity, and the genesis root, as they were:
rotating the validator key is a trust update every wallet takes by pinning
the new key (until then a wallet refuses the new key's roots, and afterwards
the old key's). Under validator sequencing it is a new network. Every node and every wallet of the
network sets the same things and derives the same identity; nothing is
fetched and nothing is trusted on first contact.

Two things bind the identity:

- **The genesis leaf commits it**, in the field where a block has its sigil
  root: `genesis_leaf = history_leaf(0, empty window root, network)`. The
  history tree is append-only, so every root of the ledger commits to that
  leaf. Two networks therefore have no root in common, the genesis root
  included, and everything that binds a root is particular to its network:
  an account identity (it hashes the root the account was created against),
  a sigil's anchor, a coin's time, and every proof. A sigil anchored on one
  network is stale on every other.
- **The validator signs it with each root.** A root signature is over
  `H(0x2d ‖ network ‖ root)` (`crates/core/src/validator.rs`), not over the
  bare root. A client verifies it under its own identity, so a signature made
  for another network verifies for nobody on this one.

Either binding alone would leave a gap. With only the genesis leaf, a client
that has no root of its own yet, or that follows a served root without first
proving it extends one it holds, could still be handed another history's
root under a signature that verifies. With only the signature, the roots,
account identities and addresses of two networks would coincide at genesis.

A re-sync uses the same parameters and replays the same DA history from
the same origin. Incompatible protocol changes bump the consensus version.
Independent deployments with the same consensus and pinned keys use distinct
DA markers. Starting a fresh history with every input unchanged reuses the
identity and genesis root, so wallets still accept the previous history’s root
signatures under the same validator key. The L1 chain, scan origin, bridge
script and genesis deposit are outside the identity preimage. The genesis
deposit is deliberately so: it pays an account bound to the genesis ledger,
which the identity fixes; block 1 binds it instead (see the
[genesis leaf](#consensus-state-one-accumulator-block-structured) above).

Tests and in-process fixtures can use the **unbound identity**, `H(0x2c)`.
It lets one set of fixtures serve ledgers of every window. The node, CLI
wallet and browser wallet derive their identities from configuration, even
when the DA marker is empty.

**Compatibility.** The identity changes the genesis leaf, so every ledger
root, account identity, address, commitment and signed root differs from
consensus version 13, with the other format changes of version 14. The
network identity also covers the consensus version, so each later version
change gives a new genesis leaf and history. Nodes
require sidecar format 31 and refuse incompatible data directories (exit 65),
which are then re-synced.
Wallets write keyfile format 56 and refuse older keyfiles, formats 43 to 55 included, without migration.
In both sequencing modes a wallet needs the network's `marker`, windows and
sequencing mode, and its publisher key: under
L1 sequencing the configured publisher key, and under validator sequencing
the validator key, which is the publisher there (`Network::pinned_publisher`;
a separate `publisher_key` is then optional and must equal `validator`).
A wallet is not made, opened or restored without them, nor under a marker
that is not whole bytes of hex, at most the 32 of a txid: made under `5c0`,
it would be another network's once the marker is corrected. A node refuses
the same markers at startup by the same rule (`check_da_marker`), on the
in-memory DA as on Bitcoin. A valid marker keeps the case it is configured
in, which the identity hashes.
The CLI reads its settings from the shared config file, and the
browser wallet from `network.json`, which each deploy workflow fills from the
node config it deploys (`deploy/network-identity.py`,
`deploy/staging/network-json.py`): the marker, both window sizes,
the sequencing mode, the validator key and, under L1 sequencing, the
publisher key, with the node's
defaults for a window the config leaves unset. Both read the config through
`deploy/node_config.py`, which takes only plain `key = "value"` lines under
bare `[section]` headers and stops the build on anything else in the file,
so a setting written in an unsupported form stops the build. It also stops
on a value the node itself would refuse at startup: a marker that is not an
even number of hex digits, at most 64, and a pinned key that is not an x-only
secp256k1 key (64 hex digits are not one unless they are the x coordinate of
a point on the curve). A wallet whose
identity differs from the node's rejects its root signatures. A wallet configured for a network without
its publisher key (under validator sequencing, its validator key), or under
validator sequencing with a `publisher_key` other than its validator key,
would derive the identity of a network no node runs, so it is refused
(`Network::require_identity`) before an account is made, opened, restored or
imported. The network configuration lets a wallet start offline at the
network's genesis root.

**A stored wallet names its network.** A keyfile and a backup record the
identity of the network the account was made on (`Wallet::network`). The
keyfile format stays the same when a deployment changes its DA marker.
The old keyfile can still be read, and the same words still find the old
backup at the courier. `WalletService::open`, `restore` and `open_gift`, and the browser's
keyfile import before it writes anything, compare the record
with the configured network first (`Network::check`) and refuse another with
`Error::OtherNetwork`, before any address is issued: the old account's roots
are not this network's, so it could never spend what such an address
received.

Version 4 adds the sequencing mode to the consensus wire identity and the
validator-batch ingest rule, on top of version 3's counted MMR roots. Both
sequencing modes use that identity. Version 9 restricts deferred replay to the
configured scan origin; version 10 adds prepared sigils and binds their signed
anchors to exclusion endpoints. Version 11 adds withdrawal commitments, claims
and bridge acknowledgements. Version 12 adds typed withdrawal openings and a
separate commitment domain for Lightning invoices (both removed in version 22);
account relations and L1 commitment hashes are unchanged. Version 13 carries each
validator-sequenced block in a batch as a signed bundle with its root, the
validator signing the block as a whole. Version 14 gives every hashed byte
string a tag of its own, binds the sigil count into a block's sigil root, and
commits the [network identity](#network-identity) in the genesis leaf and in
the validator's root and block signatures. Version 15 commits each address
to its own key. Version 16 half-aggregates account
signatures, per bundle under L1 sequencing and per batch under validator
sequencing (whose blocks carry only their sigils' anchor groups, the
validator being their publisher and their only signer), and binds anchors
and public nonces in inclusion leaves. Version 17 checks the configured
uniqueness window at every proof verification boundary in both modes.
Version 18 hashes with SHA3-256 in the MORPS fresh-sponge format under one
tag, the node merge included; it changes every hash, root and signature.
Version 19 binds payment requests to the full deployment and requires
recipient sealing for detached handoffs. Its genesis differs in both
sequencing modes.
Version 20 makes an address the account binding `H_bid(identity, blind)`
alone: a coin pays it and the receive relation takes no key.
Version 21 removes the finalised index from the account commitment.
Version 22 removes the Lightning withdrawal opening, its claim encoding and hash
domain `0x12` (retired, never to be reused): Lightning is paid through the
Lightning payout service, as an ordinary payment. On-chain withdrawal hashes
are unchanged.
Version 23 moves every proven object onto MORPS's layouts: the proven and
unproven hash families, fixed-depth 4-ary trees (the history, a window of
depth 15 built in arrival order, the sigil tree), ledgers as `(root, N)` pairs,
the sigil digest, the account's records and trees, and the account and prepare
proofs; it changes every hash, root and proof.
Earlier-version data directories are refused (exit 65) and must be rebuilt;
wallets and services must run matching versions. Ledger roots bind their
count, `H_LEDGER(root ‖ N)`; withdrawal hash domains are specified in
[protocol formats](protocol.md#withdrawals).

The consensus travels with every root a wallet relies on and every status:

- The ledger sidecar records the consensus, marker, network identity and
  `scan_start_height`, and `Ledger::open` refuses a data directory written
  under different consensus settings, a different DA marker, different pinned
  keys or a different start height.
  `glass node` then exits 65, and a version bump re-syncs every node into a
  fresh directory (the main demo: a new network, as the version is part of
  its identity).
- The validator answers `GET /root/{root}` with a `RootAttestation`: the signed
  root with its ledger's consensus and marker. The two labels are not signed.
  `ValidatorClient::attest` compares the consensus with the wallet's first, so
  that a mismatch is reported as one (`Error::OtherConsensus`), and then
  verifies the signature under the wallet's own network identity. That check,
  not the label, is what refuses a root from another network or from a
  history the validator has abandoned.
- Every proof the vRPC and archive serve carries their ledger's consensus
  (`AttestedResponse::consensus`), and the wallet's `VrpcClient` and
  `ArchiveClient` refuse one served under another (`Error::OtherConsensus`)
  before looking at it: the wallet checks every proof it receives, not only
  what the publisher and validator say. A node that relays the signatures of
  a validator at `[validator] url` compares the consensus and marker of each
  `RootAttestation` with its own, verifies the signature under its own
  network identity, and relays nothing across a mismatch: the
  proof goes out unsigned, nothing is cached, and the first refusal is logged.
  A wallet checks a relayed signature exactly as one it fetched, so a relay is
  never what a wallet's acceptance rests on.
- The publisher, vRPC and archive report `consensus_version`, `max_anchor_age`,
  `uniqueness_window`, `marker` and `scan_start_height` in `/status`.
  `WalletService::publish` compares the publisher's consensus with the wallet's
  once per process, before it signs anything for that publisher, and refuses
  a mismatch (`Error::OtherConsensus`): a sigil signed and then not
  submitted would hold the account until its anchor aged out.

A wallet's version is always the build's `CONSENSUS_VERSION`; its `A`, `B`,
sequencing mode, DA marker and pinned keys come from its configuration.

### DA reorganisations: the ledger never rolls back

The ledger is the validator's: a block, once ingested, is never removed, even
if the DA block it was scanned from is later orphaned. Every root the
validator has attested therefore stays a prefix of every later root, and
nothing a wallet holds is invalidated by a reorganisation. The DA chain is
where the ledger's bundles are made available; the leaf's height is the height
of the DA block the node scanned them from, which need not increase along the
ledger after a reorganisation.

Forward scanning and deferred replay share one DA-chain classifier
(`classify_chain` in `crates/node/src/cli.rs`). It classifies supplied anchors
as the same chain, a surviving fork, a lagging source, or stale history. Each
caller retains its own cursor transition and the publisher → publication-index
→ ledger order for durable rewinds. No signing, acceptance or persistence
encoding changes are involved.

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

A block is scanned whole or not at all. If the backend lists a marker
transaction in a block and then cannot return it (esplora answers 404 while its
transaction index is behind its block listing), the scan of that block fails
with `DaError::MissingBlockTransaction`, the cursor stays on it, and the loop
retries like any other transient read. Completing the block without the
transaction would lose its publication for good: the publisher would never see
its own bundle or batch land, and a follower would miss a block. The genesis
block's coinbase is the one transaction never fetched: Bitcoin Core refuses to
return it for good, it cannot carry a publication, and with an empty marker a
scan from height 0 would otherwise wait on it forever.

A checkpoint is a synced file replace, so a block that accepted nothing
checkpoints the trail only every `SCAN_TRAIL_LEN` heights. Such a block changes
nothing else, so after a crash the node rescans the blocks since the last
checkpoint, and they re-present nothing the ledger has not already refused.

Rescanning is safe because a bundle scanned a second time changes nothing.
Every sigil in it was accepted the first time, at ledger block `n` with anchor
height `a`, `1 ≤ n − a ≤ A`. At a later block `m`, either `m − n < B` and the
sigil is still in the window, or `m − n ≥ B ≥ A` and its anchor is too old —
which is why nodes require `A ≤ B`.

Historical replay is opt-in: set `scan_start_height` at the top level or use
`--scan-start-height` for an inclusive origin (`0` means DA genesis). Set the
same verified origin on nodes reconstructing a network, no later than its first
publication. With no origin configured, a fresh ledger seeds its cursor at the
live tip and skips earlier publications. This preserves bounded startup for
existing deployments, but does not reconstruct an existing ledger. The node
catches up through a captured DA tip before starting its HTTP services or
publisher.
Newer blocks are left to the live scan; replacing the captured tip stops
startup before services are enabled; this remains a restartable failure.
An unrecoverable saved scan trail exits 65 during startup as it does during
live scanning, allowing the supervisor to rebuild the directory. A network
backend reporting an empty chain while a saved cursor exists is treated as
lagging and retried; an empty in-process DA instead requires a fresh directory.
A saved
ledger instead resumes after its newest scanned height, so blocks mined while
the node was down are still processed. The scan cursor is that saved height
and block hash; the surrounding trail provides reorganisation fork points.
Restoring a deferred replay's predecessor trail never adds anchors below an
explicit origin's immediate predecessor. A reorganisation replacing that
predecessor requires a rebuild; it cannot authorize scanning below the origin.
An initialized empty chain resumes at height `0`, so a first publication mined
during downtime is not skipped by choosing a new tip.
The configured policy is persisted: changing between unset and an explicit
origin, including `0`, requires a fresh data directory. Sidecar format 16
refuses the earlier format-15 encoding that required a numeric origin.

Historical scanning follows the current DA chain. It cannot recover blocks
that existed only on an orphaned branch, or reproduce the original validator
history after those blocks changed its append-only ledger. Making orphaned
bundles available on the new chain is the publisher's job; account migration
between divergent histories remains unresolved.

A bundle that re-lands is not ingested again, but the publication index
(`/publication`, `/publications`) follows its sigils to their new locations.
Each indexed sigil must appear in a publisher-signed bundle with a verified
BIP 458 aggregate (under validator sequencing, in a block the pinned
validator signed, in a batch whose aggregate verifies) and exactly match a record accepted by the node's ledger. A different
sigil under an accepted nullifier is not that publication.

Individual sigil locations and complete-block availability are separate
facts. `/publication/{nullifier}` can name a partial carrier. A root-level
`/publications/{root}` lookup requires the scanned carriers' complete ordered
sigil set to match the body digest the canonical block's history opening
keeps (see `history-openings` below). It cannot
certify the whole block from one recognised sigil, or combine partial records
from different DA heights. A wallet links the sender's transaction only when
that complete-block lookup lists one transaction. Old index entries retain
individual locations but default to unknown completeness until re-indexed.
Historical missing entries and unknown legacy completeness can only be
recovered by replaying the original DA history. The journal only protects
scans made by this build and cannot reconstruct metadata lost before it was
introduced.

A reorganisation durably removes index locations above its fork point before
the ledger's scan trail is rewound. An exact replay can establish a new
complete location without applying the ledger block again, whether or not
the node still keeps the block's records (see `history-openings` below).

The scan loop writes public DA inputs to `publication-scan.json` before the
ledger can checkpoint past them. Index records are synced before that journal
is cleared. On restart, index writes beyond the saved scan cursor are
invalidated; a pending journal matching the checkpointed height and hash is
re-indexed. Otherwise the saved scan boundary or configured bootstrap policy
determines where scanning resumes. An initialized empty boundary still replays
from height `0`; a leftover journal on a fresh ledger does not override
tip-seeding when the origin is unset. Recovery runs before startup can return
from its saved-checkpoint check. Exact index records are idempotent.
The append-only index log also persists rewind
events and discards only a truncated final record after a crash; malformed
complete records remain errors. These local metadata changes leave consensus
and proof encodings unchanged. An older build cannot read the new rewind log
events, so downgrading also requires a fresh data directory.

## Lifetime uniqueness (range non-inclusion)

The publisher enforces uniqueness only within the **window B**. Full **lifetime**
uniqueness is non-inclusion over the whole range from the account's last
finalisation to now. The account carries it: its anchor
(`AccountRecord::anchor`, the spec's field of the same name) is the ledger
through which its current key is proven unpublished since that finalisation.
For the genesis key it starts at the ledger the identity binds; after a
ratchet, at the ledger the sigil was published in; and each Exclude step moves
it forward over three window tiles that show the key absent
([spec](spec.md#2-exclude)). **Both ends of a range are roots, and each is
located in history by a proof rather than by a number**: the range carries the
anchor root's newest block commitment, verified as that root's newest leaf
(`BlockCommitment::newest`), and ends at the newest leaf of the root the tiles
are checked under. The account supplies roots rather than an unauthenticated
ordinal as its history bounds; the servers look roots up by root
(`Ledger::history_leaf_count_of`). An account bound to the genesis root has the
genesis leaf as its anchor's newest block: its range starts there — the widest
span any account can be asked for. Note this is a property of the accumulator
an account *binds*, not of how it was created: an offline wallet binds whatever
root its device already knows (`Wallet::generate_at`), and one that knows none
binds its network's genesis ledger, which it computes from its configuration
(`Network::genesis`). The anchor is the ledger the account's *own* proof chain
attests, so successive ranges stay consistent with the account's history and
need no server trust. The account also keeps its `ledger_state` (the spec's
`ledgerState`), the newest ledger it has merged; the two coincide right after a
ratchet and after a catch-up.

**A ratchet sets the anchor to the ledger the ledger had right after the block
its sigil landed in.** A publication proof (`InclusionResponse`) is served under
that root, not the tip at query time — `Ledger::root_after`, with the block's
history path generated at that size — and `SigilInclusion::opens` requires the
block to be the root's *newest* leaf (`BlockCommitment::newest`), so a proof
re-signed at a later tip fails. The ratchet relation follows the spec's
`σ'.anchor = σ'.ledgerState = ℓ_pub` with that ledger
(`AccountRecord::ratchet`), and the next exclusion range starts at its newest
block.

The spec's
construction ("extend range given overlapping non-incl proof") tiles the range with
**B-wide hops**: a window root as of ordinal `o` proves non-inclusion over the B
blocks `[o-B+1, o]`, so tiles spaced ≤ B apart cover `[anchor, now]` contiguously —
`⌈(now − anchor)/B⌉` hops, each a `HistoricalNonInclusion` authenticated through the
tree of old states. The server pins tiles to a **fixed B-grid** (ordinals ≡ B−1
mod B, plus one tile at the tip): the verifier only needs ≤ B spacing, so grid
tiles cover any anchor, and every client's range then addresses the *same*
snapshots. Serving tiers (`tile_source`): the live window (tip tile), a small
in-`Ledger` RAM cache (LRU, newest ordinals protected from eviction), a
**disk store** (`<dir>/snapshots/<ordinal>.smt`, saved as each grid block is
appended, when the live window *is* the grid snapshot — serialization only, the
window's nullifiers in arrival order; a load rebuilds the tree and is
authenticated against the history tree), and last an O(B) deque rebuild. The save happens per appended block, not per committed DA
block: under validator sequencing the validator appends blocks between DA
blocks and a follower applies a whole batch from one, and every grid ordinal
among them is saved. A save replaces the file at its ordinal. A file can be
left by a block that a crash took back before its checkpoint and that a
different block then replaced; it fails authentication, the tile is rebuilt
from the deque, and the rebuild writes the right file over it.
The disk store is **archive-only** (`LedgerConfig::persist_snapshots`, set by
`unbounded_retention`, operator-tunable via `[archive] persist_snapshots` for
disk-constrained archives) — it grows without bound, so a vRPC persists nothing
and stays B'-bounded. The original implementation notes reported rebuilds of
roughly 0.2 ms/nullifier with tree work dominating, but did not record the machine
or revision. Measure with `crates/core/examples/snapshot_bench.rs` before making
a performance claim. Disk reloads rebuild the tree from the saved nullifiers.

A range from an old root has a tile for every `B` blocks since, so it is as
long as the history it spans, and the node's publisher, validator, vRPC and archive share one
ledger behind one lock. Proofs are therefore made through
`ledger/serving.rs`, which holds the ledger only to read: once to settle a
range's roots and tiles, then once per tile for its history path and either a
cached snapshot or what materializing one takes (its file's place, or its
window's nullifiers copied out). Loading or rebuilding the snapshot, proving
from it, and making a prefix proof happen with the ledger let
go, so a block can land between any two tiles. This is sound because an open
ledger's history only grows: every tile's path is generated under the range's
end root, and a snapshot is a function of its ordinal. A range that ends at
the tip takes the tip's tile when it begins, before another block can turn
that window into one to rebuild. The node makes these proofs on its
blocking pool, at most four at once (`rpc::proving`), and inclusion proofs
there too without taking a turn (`rpc::reading`), so neither the wait for the
ledger nor the hashing stops a thread its services' connections share. The
same holds for every other handler that reads the ledger or writes beside it:
the `/status` routes, the vRPC's tip non-inclusion and the validator's
`/root` read on the blocking pool. The publisher's `/status` and `POST /tx`
do not: they check the sigil against the ledger and write the queue on a
Tokio worker thread that first hands its other tasks to the runtime's other
workers (`rpc::holding`, through `tokio::task::block_in_place` in
`rpc::in_place`), so waiting for the publisher never queues on the blocking
pool that proofs and Bitcoin Core calls share. Each request's work is a task
of its own, which waits for the publisher holding no thread and does the
work in the poll that gets it; the request only awaits that task, so its
deadline still answers it. A request dropped while its task waits (its
deadline passing while the publisher is busy) cancels the task while it is
suspended waiting, and the publisher is never taken for it. A Tokio abort
cannot interrupt a poll in progress, and the poll that takes the publisher
also does the work, so a deadline that passes during that poll does not stop
admission. Work that has begun cannot be stopped either: it finishes with
the publisher held, and a request it outlasts is answered an empty `503`. A
`503` therefore leaves the outcome unknown. The wallet treats any `503` from
`POST /tx` as resend-later and keeps its pending signed transaction. A resend
of a sigil the publisher admitted is answered with the same receipt while the
sigil is queued or in flight, and with `409 in-ledger` once it has landed;
the wallet then fetches the sigil's publication proof and accepts it as its
own only if the published sigil matches the one it signed. A landed sigil
may also be answered `422 stale`: admission checks the anchor's freshness
before the spent nullifier, so once `A` roots have passed the anchor (the
next block, with `A = 1`) a resend is refused as stale whether or not the
first submission landed. A `422` leaves that outcome unresolved; a client
looks for a matching publication before treating the submission as failed.
The wallet does not re-sign on `422` alone: it first proves the sigil absent
from the `A` blocks after its anchor, and keeps the signed candidate when
that proof is not to be had, as it is not for a sigil that landed. The node's own
writers, the scan commit, replay reconciliation and the sequencing loop, do
the same before they block: the ledger commit, the publisher's reorganisation
log entry, and the scan journal and publication index writes around it,
which sync to disk as well. The publication and explorer routes read that
index on the blocking pool, since the scan holds it through a sync. So a
block reaching disk does not stop a runtime thread either. The bridge's
handlers still read the publication index where they run. A standalone archive owns its ledger, and its proofs take
it the same way through the archive's own lock. An inclusion lookup on the
vRPC finds its block through an in-memory index of nullifiers, so a miss
reads no block and a hit reads one, however many are retained. A ledger
without a sigil log keeps that index over its retained blocks
(`RetainedIndex`), derived from them, rebuilt when the ledger opens and never
written; a ledger with a sigil log, which an archive's is, asks the log's
index and keeps no second one. Both find a recurring nullifier's first
occurrence from a given block by binary search. What remains as long as what
it describes is memory: those indexes and the root index each hold an entry
per retained nullifier, logged nullifier or leaf.

The prepared-coin lookup (`GET /landing/{nullifier}/{d}/{t}/{after}`,
`Ledger::landing`) finds the exact pair `(d, t)` after the prepare proof's
excluded anchor, which is the ledger the account's exclusion reached. A
pruned vRPC answers from its retained blocks and refuses (`410`) when a block
after the anchor has left them; a ledger with a sigil log, an archive's,
reads the log over the whole history. The in-memory recurrence index is rebuilt from the existing sigil
log, including after reopen, and follows truncation. Clients check the
record's path in its block's sigil tree, the block as the newest of the
attested root the response names, and the prefix proof from the prepare
proof's excluded anchor to that root; `next` refuses a landing more than `B`
blocks after that anchor.

Expiry evidence (`CandidateExpiryResponse`, `vrpc::candidate_expiry`;
`docs/shielded-csv-sigil-mac.md` §10 item 12) shows that a sigil `(d, t)`
anchored at ordinal `a`, under nullifier `nf`, can no longer land, its last
admissible block `D = a + A`. It opens the window leaf for `nf` at a block
`m` with `D ≤ m ≤ a + B`, every opening under one root (the server's is the
root right after `m`, the tip's while the tip is at most `a + B`, and block
`a + B` after that), and a prefix proof from the anchor's root to it fixes
`a`. The leaf is a gap, or it is present with head `H` and the blocks of
`(a, m]` with entries under `nf`, in increasing ordinal, link to `H` over a
start: those of `(a, D]` entry by entry, none of their entries `(d, t)`, and
those of `(D, m]` by their segment alone or entry by entry. The start is the
empty head (the list began after `a`, or restarted after `nf` left the
window), or a link whose preimage `(prev, s, n0)` is given with `n0 ≤ a`, so
it commits to no block after `a`. Spam under `nf` does not defeat it. It is
sound while `A ≤ B`: an entry landed in `(a, D]` is at most `B` blocks before
`m`, so the list did not drop after it and `H` commits to it. While the tip
is before `D` the evidence does not exist yet. It can be made while the
ledger retains every block of `(a, m]` and the window at `m`, and, when the
list goes on from before `a`, the nullifier's blocks that give the starting
link: its newest at or before `a`, which is in `(a − B, a]`, and the head
before that one, from the `B` blocks under it. The tip's window is always at
hand, so a pruned vRPC at `retention = B` serves a list that began after `a`
from its tip at any tip in `[D, a + B]`; past `a + B` the window at `a + B`
must be rebuilt, and an archive serves it.

**Built:** `RangeNonInclusion { anchor_block: BlockCommitment, tiles:
Vec<HistoricalNonInclusion> }` in `ledger/mod.rs` — the window tiles of a
range, `verify` opening the anchor block under the anchor root, walking every
tile, checking overlap coverage from the anchor block's ordinal (the tile
ordinal is bound via `History::verify_inclusion_at`), and requiring the last
tile to be the newest leaf of the root the tiles verify under. Produced by
`Ledger::range_non_inclusion` on every ledger shape; served by the vRPC (within
B') and the archive (any gap — the dormant-client fallback) as
`RangeNonInclusionResponse` over `GET /non-inclusion-range/{hex}/{anchor}`,
with clients on both. With `?max_tiles=N` a range the tip is more than `N`
tiles away for ends at the ledger right after the block of its `N`-th tile
(`Ledger::root_after`), chosen in the hold that plans the range, which is
then the range to that root (`serving::range_non_inclusion_to_tip`): every
tile but the tip's is on the grid, so those are the first `N` tiles of the
range to the tip.

**Consumed by the account's Exclude steps:** `Wallet::verify_lifetime_uniqueness`
checks a `RangeNonInclusionResponse` for the wallet's current key against the
wallet's *own* anchor and its own known `B` — the anchor is never read out of
the response, which is what stops a server shrinking the range (by opening a
later block, or by stopping short of the tip) to trivialise it.
`crates/wallet/src/service.rs`'s `publish` runs it before every fresh signing,
with tiles from the vRPC within B' and the archive beyond, has the validator
attest the root the range ends at, and then catches the account up to that
root (`WalletService::catch_up`). It takes the range a page of at most
`RANGE_PAGE_TILES` tiles at a time, each page from the anchor the last one
reached and verified there: a range that stops short of the tip is a page to
go on from, once a consistency proof places its end on the history of the
ledger state, behind it or past it, and only one with fewer tiles than the
cap, at a tip that extends the ledger state, ends the catch-up. Each page enters as Exclude
steps of at most three tiles each
(`Wallet::exclude`, a shorter step padded by repeating its first tile), each
step but the last ending at the ledger its last tile is the newest of
(`BlockCommitment::ledger`), over a range to that ledger the services serve.
The sigil then anchors where its exclusion evidence was checked. The relation
fixes the step's size, so a range of any length enters the proof chain three
tiles at a time.

**Publisher admission.** The publisher authenticates the sigil against
its ledger and checks the bounded pair-replay window. Wallets establish the
account history with Exclude and Disprove, using the account's own anchor.
Prepare binds the resulting excluded point for the shared landing check.
MORPS verifies recursive proofs on networks configured for it. Mock uses
stub proofs. See [account relations](relations.md).

### Sequencer recovery, indexing and service limits

Both sequencing modes run one publishing pipeline over one record. Every
publisher event is appended to `bundles.jsonl` and applied to an index of it
with these tables: the payloads published (bundles under L1 sequencing,
batches under validator sequencing) with their handles, landings and whether
they were ingested, and, under validator sequencing, the signed block bodies
with the batch that posted each. The flush loop, landing notes, reorganisation
handling, carrier lookups and startup read that index in either mode.
A persisted publisher keeps it in `publisher-index.sqlite`, a transactional
disk index of `bundles.jsonl`; an ephemeral one keeps the same tables in
memory. Each applied event checkpoints its log offset atomically
with its index changes, after the audit log has been synced. Normal startup
seeks to that offset and streams only subsequent complete events, applying
them in one index transaction. A missing
derived index is rebuilt by streaming the full event
log. The derived SQLite cache is format 10. The node itself empties a cache of
any other schema, older or newer, and rebuilds it from the log the same way,
so an upgrade needs no operator step; there are no migrations between cache
schemas, and the signed audit log and queue are never changed by this. A file
that is not a readable SQLite database is not treated as a cache: it refuses
startup and is left as found. Stop the node before removing only
`publisher-index.sqlite` and its SQLite WAL/SHM
companions to rebuild the cache from the retained `bundles.jsonl`. Preserve
`queue.bin` and the audit log throughout; the cache cannot replace either.
Upgrading a publisher resumes its existing queue and signed log. Before
downgrading an L1 publisher to a release that tracks only the newest bundle,
pause submissions and let the queue and all outstanding bundles land. The
older release can otherwise miss conflicts with sigils in earlier bundles.
Do the same before downgrading an L1 publisher to a release from before
[replacements of dead sigils](#publisher-admission). Such a release drops,
at startup, every queued sigil whose nullifier an outstanding bundle holds,
and rewrites `queue.bin` without it: a replacement admitted beside the
bundle that holds the dead sigil it replaces would be lost, receipt and all.
With the queue empty and no bundle outstanding there is nothing to lose.
An unterminated
log tail is discarded; a missing committed prefix or conflicting signed block
refuses startup. Keep the audit log, the queue and the DA publication
records during any reset, with the one exception below.

The log's first line names the consensus version it is written under
(`{"event":"version","consensus":12}`). The publisher writes it when it
first opens its data directory, before it admits anything, so a queue never
stands beside a log that cannot say which version wrote it. A log
records one network, and a binary of another consensus version cannot
continue that network: its blocks and bundles are signed under other rules,
so no replay of them can succeed. A publisher that finds another version in
that line, or one of the events a log could start with before the line
existed, whole and with every field of its type, refuses the log as such
before it reads the queue or the index, so nothing is changed, and
`glass node` exits with status 66. That status takes that evidence and
nothing less, and it takes an empty ledger beside the log: one holding only
the blocks it builds itself, the genesis block and, under validator
sequencing, a genesis deposit's block 1. A real change of
version refuses the ledger first (status 65), and the ledger is rebuilt
empty before the log is read; a ledger of the node's own version that holds
more beside a log naming another version is no version change but damage
to one of the two, as one flipped digit in the version line would be. A
version line without a readable version, an old event with
a field missing or malformed, an unknown event or anything else in the
first line is damage too: like any damaged or unreadable log it exits 1 and is left for
repair, because acting on 66 ends a network and a damaged header must not. So a supervisor that keeps the log through
a status-65 ledger rebuild can act on 66 alone, by setting the log and the
queue aside with the ledger and starting a new network. The ledger is opened
before the log, so a consensus change usually shows as 65 first and 66 on
the next start.

Startup then brings the ledger, the log and the queue back in step. The modes
differ only in what the ledger already holds. Under validator sequencing a
block is in the ledger from the moment it is sequenced, so startup checks the
ledger's tip against the indexed signed root and applies missing consecutive
blocks. The log holds signed blocks only, from `Ledger::first_signed_ordinal`
on (block 2 when a genesis deposit's block 1 is the ledger's own, block 1
otherwise): a ledger holding nothing beyond its own blocks replays the
whole log, or starts beside an empty one, and a log holding a block below
the first signed one, a ledger tip beyond the log, a logged tip under
another root or a gap before a signed block refuses startup. A rebuilt ledger still replays all missing signed blocks: rebuilding
history necessarily costs work proportional to that history. Under L1
sequencing a bundle reaches the ledger only when it is scanned back, so the
publisher logs each landing before the scan checkpoint and marks each L1
bundle ingested afterwards. In both modes, two transactions carrying the
same payload in one block produce two landing events and a single ingestion
event when the payload first lands. Startup first drops every landing above the
checkpoint’s scan cursor. An outstanding bundle with a landing left was
scanned and checkpointed, so startup records its ingestion, with any
acceptance the retained blocks show, as it does for a bundle ingested before
whose later copy landed in the checkpointed block, including a
bundle in which the ledger refused a sigil: that block is not scanned again,
and a bundle left outstanding would be watched and counted against the
admission bound for good. Startup restores the remaining bundles for resubmission and
conflict checks. In both modes the queue loses every
sigil whose nullifier the ledger already holds as spent. Under L1 sequencing
it also loses sigils already signed into outstanding bundles; a queued sigil
that differs from the outstanding one under its nullifier is that one's
replacement and stays ([Publisher admission](#publisher-admission)). The publisher
writes the log before the queue file, so a crash in between
leaves a block's or bundle's sigils in both; an older queue file can hold
sigils ingested long before. Dropping them at startup means `POST /tx`
answers such a sigil as already in the ledger and `/pending` does not list
it, from the first request.

Bundle signing is deterministic, so the same sigils bundled twice are the
same bytes. The index treats a repeated publication as the same one: it is in
flight again and is sent in a new transaction, like any bundle the DA layer
has to carry once more. Its earlier landings are dropped from the index, so
that a restart before the new broadcast does not take one of them for the new
publication having been scanned. Each publication of a bundle's bytes is a
generation: the index row's number, which grows with each repeat and which
the log replays to. The publisher gives it with every publish and retry, so
a retry after a restart, before the new broadcast, is a retry of the new
generation and not of the earlier one. A scanned carrier belongs to the
generation it was sent for, as the log has it from that broadcast or the DA
backend still knows it, for the payload the scan read: a txid does not
commit to the witness, so a carrier of other bytes under the same txid is
not attributed so. One of an earlier generation is not logged as a landing
of the current one, which still has to land itself, unless the ledger
accepted a sigil from it: under L1 sequencing that copy is then logged as
the bundle's landing once the ledger has the block, with the acceptance, so
the bundle is never taken for refused for good once that block is pruned.
That landing is logged after the ledger's checkpoint, so a crash between the
two leaves it out, and a bundle the ledger has since pruned that block of
can then be judged so. Each such attribution
is logged with the scan (`carried`), keyed by the txid and the payload
together, so it stands after the backend forgets the carrier and in a full
rescan. A retry asks about every carrier of the current generation the
scan found, also one whose broadcast was never answered and whose scan a
reorganisation dropped, beside the handles its broadcasts were answered
with, which are kept apart. The backend is told of each scan, for that
txid and payload together, so a scan of one payload's carrier never lets a
record of another payload under the same txid go, and told again on startup, after the scan cursor is reconciled (which drops scans
above it like landings), and before each flush, for anything it still
holds, in scan order. A reorganisation or a reconciliation that drops a
scan withdraws that word, and the same startup and flush pass withdraws any
word whose scan no longer stands, as after a crash between the two; each
looks only at the words the backend still holds, so a reconciliation that
drops every scan of a long history costs no more than that. A
record is forgotten only if its word still stands once the backend has
answered. A carrier neither knows counts by its payload.

On a Bitcoin DA the publisher pays for each publication from its own address,
at the fee rate [the architecture notes](architecture.md) describe (on Mutinynet the
configured floor, 1 sat/vB by default; on a `bitcoind` backend an estimate
between that floor and a cap), and
returns the rest to that address. The address is public, so
what a publication spends is chosen and bounded, not everything the address
holds: after the anchor (below), the largest outputs among the confirmed
ones and the unconfirmed ones of the publisher's own transactions, as few as
fund it and at most 16 in all, leaving out any output worth no more than its
input costs at that rate (58 sats at 1 sat/vB). Any number of small outputs sent to the address
therefore cannot push the transaction past the standard 400 000 weight units
or displace the publisher's funds. Taking only what it needs leaves the other
confirmed outputs for the publications after it, each of which needs a
confirmed anchor of its own; small outputs are not swept up. The change must
be at least the dust limit. When the chosen
outputs do not cover the fee and that change, the publication fails with
`insufficient funds`, naming what it needed, what the outputs hold and how
many were left out, and no transaction is built. The choice is ordered by
value and then outpoint, so an unchanged set of outputs gives the same
transaction when a publication is built again. Each chosen output is then
asked about by itself before signing, and one a transaction on the chain or
in the mempool already spends is dropped and the choice made again:
esplora's listing is not reliably mempool-aware and is not filtered through
its address-mempool page, which holds 50 transactions and can be cached,
and a watch-only wallet's listing can be behind its node. On esplora a
spender counts only if the backend has it pending or confirmed on the best
chain, so an output a reorganisation gave back is funding again. The
first input is the publication's anchor, described below. Each chosen
output's own transaction must also be there, pending or confirmed on the
best chain, since a cached listing can hold an output a reorganisation took
out, and a new anchor must be confirmed on the best chain. One attempt
asks about four choices; outputs it found
spent are remembered until a publication is built, so a listing that keeps
offering them is worked through over successive attempts. The marker
search runs off the async runtime's threads.

A publication's handle is its transaction, and the publisher has it once
the backend accepts the broadcast, whether or not the backend then shows
the transaction or lets it be read back within the wait that follows: the
log records the handle, and later rounds ask the backend for it. A handle
a bundle already has is not logged a second time.

The publisher asks the DA layer in two ways. It publishes a new bundle, and
it retries one it has no handle for or whose handles the backend does not
know. A handle is known only while the backend has a transaction under it
that carries the bundle's bytes. A txid does not commit to the witness,
where an annex is: two payloads of one length built on the same outputs
are one txid, the backend keeps the first to reach it, and a
reorganisation can confirm either. So the node reads the transaction back
each time, as the active chain or the mempool has it: a confirmed one from
the block that confirms it, once the backend reports that block on the
best chain (a cached status can name one a reorganisation left behind),
and a pending one from the mempool (on esplora, the address's mempool
page). A plain lookup by txid does not do: electrs answers it from the
blocks it stored, orphaned ones included, before its mempool, and a
Bitcoin Core wallet keeps the witness it first saw. A confirming block on
the best chain that the backend cannot return leaves the publication
unsettled. Every question about whether esplora has a transaction, the
ingestion check that decides whether a commit or a held transaction needs
sending again included, is answered on the same terms. A confirmation
counts only in a block the backend reports on the best chain, since
electrs caches the status that names it, and comes first: the mempool
page can be cached too, and hold another witness for the txid, or list a
transaction that has left the mempool. The ingestion check therefore does
not go by the page at all; a read-back takes a row from it next, only once
its txid is recomputed, and before any lookup by txid that could fail.
Otherwise, a status of 404 included, the spend of the transaction's first
input decides:
spent by it in the mempool, the transaction is pending; spent by it in
another block on the best chain, it is read from that block; not spent by
it, it is absent. Spent by it only in a block off the best chain, it may
have dropped or be back in the mempool past the page, and that cached
answer settles nothing, however long it lasts. Such a transaction is not
ingested, so its own bytes go out again, and its handle is reported not
known while a record of the node holds it, so the flush retries and the
record carries on, which never pays for a second landing. Without one,
the handle is neither known nor unknown and the bundle waits: a new
transaction is never built on that evidence. The
scanner reads marker transactions from the block it is scanning in the
same way, reading a block from esplora once however many it holds. A
block read from esplora must match its hash and commit to its transactions
and their witnesses; one whose coinbase has a BIP 141 commitment output
yet no witnesses at all is refused, though the plain commitment check
accepts a block stripped of them. A transaction read from verified data
without any carrier is not the publication; one from an address page,
which may leave witnesses out, is unreadable. A handle under which the backend has another payload stays
unknown, whatever the node remembers and across restarts. A handle it
cannot read back, such as a pending one past esplora's 50-transaction
page, settles nothing; if no other handle of the bundle is known, the
flush round leaves that bundle for the next round and goes on with the
rest, as it does with any bundle whose retry fails.

Every requested landing of a bundle has a record: its anchor, a confirmed
output at the publisher address, and every attempt signed for it, each
attempt's transactions in full. Every attempt's first transaction, the
annex transaction or the commit, spends the anchor as its first input.
Only one transaction can spend an output, so at most one attempt of a
record can confirm on any chain. That is the publisher's fee guarantee,
and it does not depend on what the backend says: an answer that is
stale or wrong can change when the node sends, or what, but cannot fund a
second landing. Sending an attempt's bytes again adds no fee exposure.

A retry carries the record of the bundle's current generation on:

- An attempt the backend shows carrying the bundle's bytes is the answer,
  confirmed or not. One it may have but cannot read back stands too.
- Otherwise the anchor's spender decides. Spent by one of the record's
  attempts that the backend has, pending or confirmed on the best chain,
  that attempt is sent again, and is the answer once the backend takes it;
  for a commit that won, that commit's own reveal. A cached answer naming
  an attempt the backend no longer has settles nothing. Unspent, and its
  own transaction there, the newest attempt is sent again. If the backend
  refuses it and an input beside the anchor is gone, another attempt is
  signed on the same anchor with other inputs beside it, and the next
  block-height lock time so that it is another transaction even on the
  same outputs, and sent. So is one, at the rate a new publication pays
  now, when Bitcoin Core refuses it for paying less than its mempool takes
  (below its minimum relay or mempool minimum fee rate, as once the minimum
  rose and evicted it) and the anchor is there: confirmed on the best chain
  and unspent; an older attempt with all its inputs there is sent first,
  as rates can fall between attempts and it may pay enough. The inputs
  beside the anchor may include ones earlier attempts of the record spent:
  Bitcoin Core's watch-only wallet keeps counting an output spent by a
  transaction the mempool evicted and leaves it out of its listing, so
  those are asked of the node itself (`gettxout`) and taken when it has
  them confirmed, unspent and at the funding address. Another attempt has the same anchor and otherwise the same
  feerate, so a refusal for anything else, or a rate limit, signs nothing
  and keeps the slot: a replacement that mempool policy wants paid more is
  refused, and the earlier attempt stays the one that can land. A record
  signs at most eight attempts.
- An anchor that the backend cannot settle, such as one whose cached spender
  is an attempt of ours a reorganisation took out, is handled as unspent:
  the newest attempt is sent again. Once the backend refuses it and an
  input beside the anchor is gone, an older attempt whose inputs are all
  there again, as a reorganisation can make them, is sent; failing that,
  another is signed on the anchor, if the anchor is there: its transaction
  confirmed on the best chain and nothing live, pending or confirmed,
  spending it. A new attempt on
  the same anchor is as safe whoever spends it; one on an anchor that is
  gone could not relay and would reserve the inputs beside it. Nor is one
  signed on an anchor paid to another address than the configured funding
  key's, as a record saved before that key was changed: its first attempt
  pays the funding address it was made under (the annex transaction's
  change, or the reveal's output), and an attempt the new key signs could
  never spend that anchor. Its saved attempts are still sent again, and
  looked up on that address's esplora mempool page, where they are listed;
  Bitcoin Core is asked through its watch wallet, set up from the configured
  address and descriptor together and still holding the old descriptor. An input counts as gone when a live transaction spends it, or when the transaction
  that made it is neither pending nor confirmed on the best chain.
- An anchor that another transaction, confirmed on the best chain, spent
  is lost: no attempt of the record can land, and the retry fails with
  `anchor lost`. The record is never moved to other funding, which would
  give up the guarantee; the bundle stalls for the operator. With the
  publisher's own key the only one that can spend its outputs, and every
  output a record's attempts spend reserved, this takes something outside
  the node spending its funds. With Bitcoin Core, a mempool spend that
  appears between the spender and UTXO queries can also cause a transient
  `anchor lost` result. The next retry checks the anchor again.

On a `bitcoind` backend a commit-reveal publication's fee can be raised
(`[publisher] fee_bump_blocks`, 0 and off by default). Before each flush, a
reveal that Bitcoin Core's mempool has held for that many blocks, with no
transaction of the mempool spending its output, is replaced: another reveal
of the same commit output, with the same payload under the same marker, and
one more input, an output of the publisher address, which pays the higher
fee. The commit is never replaced. Through the reveal, the higher fee pays
for the commit too, and for every unconfirmed commit whose change that one
spends (child pays for parent), so the newest reveal of a chain of flushed
batches lifts the commits before it without evicting anything; a reveal
whose output a later commit spends is lifted that way, never replaced. Each
stuck reveal is raised by itself, so commits that two of them depend on can
be paid for twice, up to the cap.

The replacement aims for the rate a new publication would pay, and for at
least half again what the reveal and its unconfirmed ancestors pay now
(and at least the incremental relay rate more), at most `fee_cap` over
the package, and follows BIP 125 as Bitcoin Core applies it: it pays more
than the reveal it replaces by at least the incremental relay rate over its
own size, at a higher rate of its own. Every reveal signals replaceability
(its mined `nSequence` is below `0xfffffffe`), and Bitcoin Core 28 and
later replace without it. A reveal already paying the cap, or one whose
replacement BIP 125 would take past it, is left, and the node says so
once. The input it adds is, in order: the one an earlier bump of that
reveal added, the commit's own change, or the smallest confirmed output
that pays for it, one another reveal of the same commit spends included
(they conflict on the commit output). One the wallet no longer lists
because an evicted reveal of the commit spent it, the commit's own change
included, is asked of the node (`gettxout`) and taken if it is there, at
the funding address and spent by no other record; the change may be
pending with its commit. So it adds no unconfirmed transaction the reveal
did not already depend on. A replacement saved by an earlier
bump whose broadcast did not go through, as when the node stopped, is sent
again before another is signed. A replaced reveal waits the same number of blocks again
before the next bump, counted from its own entry into the mempool. A
restart of the node keeps that count, as Bitcoin Core still holds the
entry; a restart of `bitcoind` starts it again, because Bitcoin Core
reloads its mempool at the tip it restarts at.

The replacement is another attempt of the record, sharing the commit, saved
before it is broadcast. The anchor and its spender are unchanged, so the
record's guarantee stands: at most one attempt confirms, and a lost anchor
is detected as before. The old reveal's handle is no longer known once it
is replaced, so the flush that follows retries the batch, and the retry
answers with the reveal the backend has, the newest first, without
building anything (see above); the log records it as one more handle of the
batch. The scan attributes a landing of any of the record's reveals to the
batch, and a record is forgotten once the reveal that landed is recorded
and deep enough. When none of a commit's reveals is pending, the newest is
sent again, and an older one if the backend refuses it. One Bitcoin Core
refuses for paying less than its mempool takes, as once the mempool
minimum has risen and evicted it, would be refused every time; so before
each flush, whatever `fee_bump_blocks` says, a record whose commit won its
anchor, pending or confirmed with its envelope output unspent, none of
whose reveals the node takes back, newest first, and one of which it
refuses so (another may be refused for an input a reorganisation took out)
gets another reveal of that commit signed the same way, with one more
input from any output there is: it pays the rate a new publication would pay
now over its own size, and lifts a pending commit to that rate with it. It
conflicts with every other reveal of the commit, so the guarantee stands.
A record keeps one of its eight attempts for signing on its anchor again,
so a reveal is raised or signed again at most six times. A replacement
the backend refuses is dropped from the record again only by the call
that signed it; one saved earlier, which an earlier broadcast may have
sent to peers, is kept. Before each flush the publisher sorts the
bundles that flush looks at (at most 32: the newest and a page of the older ones) into those the ledger
can still accept something from, each with the generation it is
published for, and those it can accept nothing from, every sigil dead
(see above). Only the first get a new fee from either path; every other
record, a dead bundle's or one the flush did not look at, has its saved
reveals sent again and nothing signed. Until the next flush, the
retries of the dead ones sign nothing either: no new record and no other
attempt on an anchor. Attempts already signed are still sent, and the
retry's error is logged and skipped like any other of a dead bundle. A
new bundle, in neither list, is published as usual.
Neither the payload nor the state file's format
changes.

An anchor is a confirmed output so that nothing a later publication does
can make it vanish. A record's other inputs may be unconfirmed change of
the publisher's own; if one of those goes, the next attempt takes other
inputs beside the same anchor. With no confirmed output to anchor on, a
new record waits for one (`no confirmed output to anchor a publication
on`), as when the only funds are the change of a publication not yet
confirmed: a publisher with one output at its address starts one record
per block, and one funded with several outputs starts as many.

Every output any attempt of a record spends is reserved: no other
record's attempt spends it, so two bundles cannot share an input, nor so
a txid, nor kill each other's attempts. A record belongs to one generation
of its bundle. A bundle asked to land again, the repeated publication above,
must land again, and the earlier transaction may be the one already
scanned: the new generation gets a new record on an anchor of its own, and
is never answered by a record of an earlier one, also after a repeat that
failed before its record was made. A record of an earlier generation keeps
what it spends reserved, since one of its attempts may still land.

The records are written to `da-publications.json` beside the publisher's
log, in the same directory (the first configured `data_dir`, `[archive]`
before `[vrpc]` before `[publisher]`), before every broadcast, whole,
through a synced temporary file. A change whose save fails is not made, so
nothing is sent that a restart would not find, and a restart carries every
record on with the same anchor and the same signed bytes. A record is
forgotten once its winning attempt is confirmed 100 blocks deep and that
attempt is the carrier the publisher last logged a scan of for the record,
so a retry that may still come always finds it and the log attributes the
landing without it; a recorded scan of an attempt a reorganisation replaced
lets nothing go, and a reorganisation that disconnects a landing less deep
than that reopens the same record. The record keeps the height the
carrier was scanned at. Pruning uses the reported tip height to select records
scanned at least 100 confirmations back. With Esplora, each pass walks verified
header links from one revalidated tip through the oldest candidate landing.
A landing reported below the height its carrier was scanned at is not a
candidate, so a stale or wrong status cannot send the walk further down. Each
landing must have at least 100 confirmations in that walk, and its block
must include the exact stored witness. A header walk that errors partway
still proves the landings it verified above the failure, and leaves the rest
in place. The publisher's reconciliation gives each carrier the backend holds
the scan height its log has, so a reorganisation that mined a carrier again
lower down, with the writes of its revocation and rescan both failed, does not
keep the old height and its record for good.

A file of another format, one that cannot be read, or one holding an attempt
that does not spend its anchor first, is not an annex transaction or a commit
and its reveal, or carries other bytes than the record's payload, two records on
one anchor or of one generation of a bundle, or a recorded carrier that is
none of its record's attempts or has no scan height stops the node. Without a
`data_dir` the records live in memory, and a restart forgets them: a
transaction whose broadcast failed without an answer can then be followed
by a second one.

Before upgrading a publisher that kept no DA publication records, pause
submissions and drain pending publications. The upgrade starts with an empty
sidecar, so a pending broadcast and its retry can both confirm and incur fees.

A record keeps its anchor and every input of its attempts reserved until it
is pruned; nothing releases it earlier, since an attempt that cannot relay
now may relay again after a reorganisation. So funding can stay stranded: a
bundle whose sigils have all expired, whose payload no longer fits its
anchor once a reorganisation took out an input beside it, keeps that anchor
reserved, and a replacement then needs other confirmed funding at the
address, failing with `NoAnchor` until some arrives. The same reservation can
remain if an earlier carrier settles the bundle after the current generation
has saved a signed attempt that never relayed. This includes an outstanding
legacy carrier landing after an undrained upgrade.

The main L1 deploy fails on status 65 or 66 with the data in place, and
moves the entire node directory aside only when it starts a new network
(`deploy/install-node.sh`); an explicit staging reset sets the staging
node's whole state aside, since it starts a new network
(`deploy/staging/restart-node.sh`). Pending attempts are then absent from
the active directory, so a resubmission can fund a new anchor.

A validator setup requires its pinned signing key before it can admit
transactions or persist. The publisher audit log includes `carried` events,
which older builds cannot read. A ledger resync recovers posted validator
batches from DA. Keeping the publisher directory also preserves its signed
log, unposted blocks, and queued submissions.

A rollback that keeps the signed publisher state works only between
builds that are otherwise compatible: the same consensus version, and the
same publisher log apart from `carried`. Across a consensus-version change
the older binary refuses the log (status 66), and its deploy sets the
signed state aside. An ordinary staging deploy refuses a build that
changes the network identity, as a consensus-version change does; only an
explicit reset (`reset_staging_network`) starts a new network there, and it
retains none of the old one's signed state. Between compatible
builds, to roll back a validator node while retaining its signed publisher
state, pause
submissions, drain pending publications, and wait until the newest landing
has six confirmations. Stop the node and back up
its data directory. Remove only the `carried` lines from `bundles.jsonl` and
set aside `publisher-index.sqlite`, its WAL and SHM files, and
`da-publications.json`. The older binary rebuilds the index from the
retained log. A reorganisation of six blocks or more can still reopen a
landing after its DA record has been set aside.

Before applying a carried L2 block, a follower previews the post-block window
root. When no block leaves the window, it computes only the gaps the inserts
write and their ancestors over the live tree (`IndexedTree::root_after_appending`),
leaving it untouched and copying nothing; when a block leaves, it rebuilds the
window from the retained blocks without it, the same O(window) work ingest does.
A rejected body changes neither the tree nor append-only history.

A persisted publisher's historical bodies and publication metadata stay on
disk, in either mode. SQLite has a bounded page cache. Explorer pages
read at most 360,000 encoded body bytes (with one block always allowed) and at
most the requested count, releasing the publisher mutex between requests.
Each flush round checks up to 32 previously published payloads for retries.
It checks the 16 newest outstanding or disconnected payloads and rotates
through older ones in pages of 16. This bounds DA lookups even after a full
ledger rebuild disconnects historical landings. Fresh work is sent separately,
one size-limited payload at a time.
Under validator sequencing, `/pending` reads only the first 100 queued
nullifiers and the queue count. It does not load active or orphaned historical
batch bodies, including after a ledger rebuild.
Under L1 sequencing it reads the 8 oldest outstanding bundles and counts the
rest, so the publisher lock is held for a bounded read whatever the backlog.
Ephemeral validator publishers reserve space for every admitted queued sigil
and stop accepting new work before the signed history their in-memory index
retains exceeds 8 MiB. That history is each sequenced block's logged body and
the batch that posts it, which carries the block a second time; the
reservation assumes the largest encoding of both. Further new submissions return `507 persistence-required`, an operator
action rather than a transient backlog. `WalletService::pay` retains the signed
pending transaction and returns without retrying. The browser background
cycle shares its retry pause
across tabs and reopen, surfaces the operator-action error, and allows an
explicit retry of that same pending transaction. Already admitted work can still
sequence; signed history is never dropped to make room. This is a demo limit: configure a data directory for a network
that must keep progressing. Persisted validators use the disk index instead.
An ephemeral L1 publisher has no such cap: its bundles stay in the in-memory
index for as long as the process runs.
The index, audit log and history grow on disk. Watched-batch queries use a partial
index containing only active batches, and carrier lookups use a unique serialized
handle index. Startup reconciliation uses indexed landing-height metadata; none
of these routine lookups scans finalized batch history.

All ledger shapes also keep a 100-byte opening per history leaf in
`history-openings`: height, post-block window root, sigil root and the
block's body digest, written when the block is applied (at ingest or, on
the validator's own node, when it sequences the block). The body digest is
`SigilRecord::block_digest`, an untagged hash of the block's accepted
records in leaf order, each its nullifier, commitment, anchor (root and
leaf count), publisher and tag, without the list head; it is local storage,
not a protocol hash. It is zero for genesis. Each ledger block's records
are found by their body digest, among the ordinals all their anchors were
fresh at; no record of the block is read, so a pruned node confirms a block
whatever its retention. A carried validator-sequenced block is confirmed
canonical when it reaches the root the history tree holds at its ordinal,
its sigils, as the records ingest makes of them with the validator as
publisher, are found at that ordinal, and the pinned validator signed it;
the index also checks the batch's aggregate, as ingest does. A validator
signature alone does not confirm a copy. A copy with a sigil removed,
added, reordered or changed is not confirmed; one differing only in a
sigil's nonce, which no record holds, is. A pruned node so confirms a
catch-up batch larger than retention, the validator's blocks sequenced
before their batch landed, a re-post after a reorganisation, and a
journalled DA block re-indexed after a crash. Under L1 sequencing a ledger
block is the sigils accepted from all of a DA block's bundles. The index
places a scanned sigil under the retained block that accepted it; the
sigils of a DA block that no retained block accepted are taken together as
a copy of one block, found by their body digest. A block is complete when
the sigils placed under it have its body digest, so a copy with a sigil
removed, reordered, changed or attributed to another publisher is not
complete. A sigil no block accepted is placed under none while its DA
block's other sigils are in retained blocks, and does not stop a block
being complete; past retention it is among the sigils taken together, so a
copy with such a sigil added is not complete.
Open requires the checkpointed prefix, refuses missing/short files, and
truncates uncheckpointed tails. The sidecar uses format 31 and refuses
checkpoints of any other consensus version. Version 16 introduced compact BIP 458 publication bundles and
anchor-and-nonce inclusion records. Version 14 changed every hash, root and signature (see
[Consensus version](#consensus-version)) and added the network identity to
the sidecar, which is why the sidecar format moved with it. Version 16 also carries each block in a batch as its anchor groups alone,
with no publisher key or signature: under validator sequencing the
validator is the publisher, and its signature over the block, now over a
digest of the groups, is the only one. Version 13 changed the batch format
to carry each block with its root, under a validator signature over the
whole block, and publisher logs written before it cannot be replayed. Such a log is recognised by its first line
before anything is replayed, as above, and the node exits 66. A log of the
node's own version that still holds a block or batch it cannot read, or a
block its ledger refuses, stops the node with an error (status 1) rather than
have signed history skipped, and changes nothing. That log should replay, so
it is damaged and is restored from a backup; a refusal by the ledger has one
more cause, which the error names first: a pinned validator key other than
the one the log was signed with, corrected in the configuration.
(A staging reset does not wait for either status: it starts a new network
under a marker and a scan start height of its own, so its node replays
nothing and scans none of the old network's batches. An ordinary staging
deploy keeps the network and refuses a build that would change its identity.)
The old network's batches are still on the DA layer in the new one's scan
range. The validator signs each block, and each root, together with the
[network identity](#network-identity) ([protocol](protocol.md#batches)),
which covers the consensus version, so none of them verifies under the new
version whatever else the version changed, and the rescan rejects and skips
them: the new ledger cannot take up the old history, and no wallet of the new
network takes an old root as signed. A receipt names no network, so after
a rebuild under the same consensus version a receipt of the old network
still verifies under the key the new one pins.
It promises nothing there: its sigil is anchored at a root of the old
network, which the new ledger refuses as stale. A version that changes the
hash, as version 18 does, changes the digest a receipt signs, and an earlier
receipt then fails verification outright. The L1-sequenced demo, which
starts a new network, data directory and all, under the same publisher key
whenever its identity changes, has the same property for receipts. Publisher index format 7 stores compact bundle bodies and indexes outstanding bundles in publication
order; format 8 adds the root under which an ingested bundle was refused whole for good; format 9 keys each carrier by its txid and payload together, with the generation it was sent or scanned for and its standing scan, indexed by batch; format 10 holds bundle ids under consensus version 23's unproven hash, which changed their values. The node rebuilds an older index from the log on startup. Version 5 introduced the DA-order candidate-selection rule; version 6 added
durable replay-chain context and stable publication ordinals to persisted node
state. Version 9 enforces the explicit scan origin during deferred replay and
refuses earlier histories, which may already contain pre-origin publications.
Versions 7 and 8 already identified published prepared-payment and withdrawal
networks using the earlier replay rule; version 9 does not reuse either identity.
Nodes and wallets must upgrade together. Hashes, batch/receipt encodings and the
sidecar layout are unchanged. Incompatible directories require rebuilding;
retain signed publisher audit logs and pending queues throughout. Their existing
identity checks refuse incompatible source records without silently migrating
or discarding them.
Consensus version 29 states the account relations as the MORPS circuit
does: an append tree holds up to `4^D` leaves, so a Send may fill the
pending tree's last position and a Ratchet the finalisations', and
ReceiveDeposit requires an anchor holding a block; the circuit pins the
deposit leaf `H_SIGIL(d ‖ 0 ‖ 0)`'s two other slots to zero, as the clear
relation already did, which changes the MORPS key. Ingest is unchanged. Wallet
keyfile format 56 holds an account's frontiers as open or full.
Consensus version 28 makes a published sigil's leaf `H_PUBL`, kind `0x46`,
over its pair, its publisher and its nullifier's list head after its block.
Ledger sidecar format 29 holds each sigil record's head in place of its
nonce, in the sigil log and the retained blocks, format 30 each block's body
digest in its history opening, and wallet keyfile format 53 the coins of
failed incoming payments. It also carries a sigil's anchor as its leaf
count, 8 bytes, in place of its root, and its tag `t` in 16 bytes, the
first 16 of `H_TAG(d ‖ K)`: the standalone sigil is 152 bytes, an anchor
group's header 9 and each of its entries 112. Wallet keyfile format 55,
bridge store version 12 (staging data directory `bridge-v12`), publisher index format 14 and ledger sidecar
format 31 hold sigils in that form.
Consensus version 27 signs the validator's roots, blocks and receipts with
its stateful hash-based service key ([the validator key](#the-validator-key))
and names its service ID in the identity and the ledger leaves. Ledger
sidecar format 28 records the 49-byte validator key and the 32-byte
publisher ID, publisher index format 12 the larger blocks, bridge store
format 10 (staging data directory `bridge-v10`) a pending coin's receipt by
mode, and wallet keyfile format 52 a pending sigil's receipt by mode.
Consensus version 25 names the network's proof system and hashes it into the
identity. Ledger sidecar format 26 records that consensus, bridge store
format 8 (staging data directory `bridge-v8`) and wallet keyfile and backup
format 50 hold proofs that carry their proof system.
Consensus version 24 keys the window, the sigil log and every lookup by
nullifier digest, adds the genesis deposit in block 1 and hashes the network
nonce into the identity. Ledger sidecar
format 25 holds the digests and the genesis deposit, publisher index format
11 the digests, bridge store format 6 (staging data directory `bridge-v6`)
records with an optional publisher, and wallet keyfile and backup format 47
each received coin's kind.
Consensus version 23 moves every proven object onto MORPS's layouts, the
4-ary trees, the account's records and the account and prepare proofs. Wallet
keyfile and backup format 43 holds the new records, sent coins with their
fillers and finalisations, ledger sidecar format 24 the window and sigil
records, and bridge store format 5 (staging data directory `bridge-v5`) the
new handoffs.
Consensus version 21 removes the finalised index from the account
commitment, and wallet keyfile and backup format 35 holds that state.
Consensus version 20 makes an address the account binding alone, and wallet
keyfile and backup format 34 holds coins and history that pay it.
Consensus version 19 binds signed payment requests and detached handoffs to
the deployment. Wallet keyfile and backup format 33 introduced its network and
signed requests.
Consensus version 17 binds the configured uniqueness window in the account,
prepared-sigil and coin proof statements and passes it through every
verification call. Wallet keyfile and backup format 31 and bridge store
format 2 hold the updated account proofs and handoffs.
Consensus version 16 half-aggregates sigil signatures. Wallet keyfile and
backup format 29 introduced its compact publication proofs. Format 30 stored
the complete account proof statement in the wallet record under the same
consensus version.
Consensus version 15 committed each address to its own key,
`H_addr(Q, H_bid(identity, blind))`, with `Q` a free witness of the receive
relation that was only hashed; version 20 drops `Q` from the address, which
then names only the courier mailbox, and wallet keyfile format 34 follows it.
Wallet keyfile and backup format 24 add the identity of the network the account
was made on, under version 14's hashes. Format 23 added typed Lightning withdrawal openings and pending payout
state; format 21 added the withdrawal token an
unacknowledged claim goes to a gated bridge with; format 20 added withdrawal
openings and outcomes to
format 19's prepared handoffs, independent confirmation and delivery tracking,
plus the link-refresh cursor, retry attempt counts and next eligible lookup
times introduced in format 14.
Unlinked transfers retry with exponential backoff, then once every six hours;
successful links discard their retry records. Retry-only saves preserve local
progress without making a backup upload due. Formats 19 and earlier are refused
without migration; the retry metadata itself changes no protocol encoding.

Fresh validator-sequenced followers require an explicit `scan_start_height`,
no later than the first batch. A future candidate without block 1 at the tip
produces a waiting diagnostic, never a fatal inference about the origin: its
body or ordinal may be a copy, and a predecessor may arrive later. The node
continues scanning. The configured origin remains an operator-verified network
setting; setup and deploy refuse to replace an existing network's origin or
pinned keys automatically.

Deferred replay retains the original live scan trail and the deferred-source
predecessor alongside its historical cursor. It checks that live chain identity
before and after replay commits, so a fork between the old source and the live
tip cannot hide behind parent-contiguous historical scanning. Reorganisation
handling durably rewinds publication locations and publisher landings before
updating the replay context. Shorter replacement chains shorten the saved pass
boundary. A shorter networked backend that overlaps the saved replay-chain
anchors proceeds to fork discovery and reconciliation. An empty backend, or
one whose tip is below every saved replay anchor, waits rather than discarding
history.
Transient reads retry. Only a proven stale scan exits 65; other fatal
scan errors exit 1. An operator who rebuilds a validator node's ledger stops
the node and keeps `bundles.jsonl`, `queue.bin` and `da-publications.json`
in place in its ledger directory (the first configured `data_dir`,
`[archive]` before `[vrpc]` before `[publisher]`; `archive/` on staging),
moving the other ledger and
derived-index files aside, `state.bin` among them. A node without
`ledger_start_permit` then starts a new ledger and replays its log into it.
A guarded node, as staging is after an upgrade, refuses the directory
without a checkpoint (status 77) before the publisher replays anything, so
the operator first writes the network's nonce into the file
`ledger_start_permit` names; the node uses the permit up when it writes the
rebuilt ledger's first checkpoint.
In either sequencing mode startup also writes a durable landing-reconciliation event: claims beyond the
checkpointed DA cursor are cleared, and a reset with no cursor clears every
old landing. The original signed blocks and batches remain available and lost
carriers are reposted byte-for-byte. This covers a crash after landing events
were synced but before the ledger scan checkpoint, as well as exit-65 resets.
A damaged or unreadable signed log refuses startup instead of being
discarded; only a log of another consensus version (status 66, above) is set
aside by a deploy.
The publisher replays its log into the rebuilt ledger and checkpoints it
before the scan starts, so the scan resumes rather than seeding at the tip:
from `scan_start_height` when one is set, as staging's is, and
otherwise from DA height 0. That finds every earlier batch again but reads the
whole chain before services start, so the node warns at startup when it is
about to scan from height 0 without having been asked
(`unrequested_genesis_scan`); a validator that may be rebuilt should set
`scan_start_height` at or before its first batch.

Validator sequencing requires the validator's service key file
(`[validator] service_key_file`). An enabled validator refuses to start unless the
file holds `[validator] service_key` over `[validator] service_leaves`; zero
block time is rejected. L1-only demo-key behavior remains explicit in its startup
warning. Invalid batch bodies remain ordinary rejections without mutation.
