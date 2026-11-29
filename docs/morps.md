# The MORPS proof system

shielded_csv's proven objects, trees and relations are the ones the MORPS
proof system proves, so a MORPS prover can implement
[`AccountProver`](../crates/core/src/relations/mod.rs) without changing a
byte of them. This is the one document in this repository that names the
MORPS repository, its files or its crates; code and other documents cite a
section here. It says where each layout comes from (§1–§5), how agreement is
checked (§6), and what MORPS has to change to match this code (§7).

## 1. Sources

Paths are in the MORPS repository. Its Shielded CSV documents are not yet on
its main branch.

| Short name | MORPS path | Covers |
| --- | --- | --- |
| hash doc | `docs/hash-function.md` | the fresh-sponge format; the domain table (§5) |
| design doc | `docs/shielded-csv.md` | the application hash (§1.2), kind words and depths (§1.3), trees (§1.4), the block leaf (§3.1), capacities (§3.2), prefix proofs (§3.4), gap trees (§4.3), the received set (§7.1) |
| compat doc | `docs/shielded-csv-compatibility.md` | records (§3.1–§3.9) and transitions (§4.1–§4.9) against shielded_csv |
| multi-proof doc | `docs/multi-proof-architecture.md` | the account and prepare proofs (§0–§2) and their costs (§7) |
| `morps-scsv` | crate `morps-scsv` | the gadgets, record layouts (`object`) and fixtures (`testing`) |
| reference hash | `python/morpsa/sponge.py` | the fresh-sponge hash in Python |

## 2. Hash

[`crate::hash`](../crates/core/src/hash.rs), the spec's
[hashing](spec.md#hashes) and [protocol formats](protocol.md#hashing).

- **Format.** SHA3-256 in the hash doc's fresh-sponge format: 128 payload
  bytes and an 8-byte side channel a block, the side channel's first byte
  naming the domain.
- **Proven family**, side byte `0x14`, MORPS's application domain
  (`morps_hash::domain::APPLICATION`; design doc §1.2). A record's kind word
  `"SCSV" ‖ 0^3 ‖ kind` sits at bytes 120–127 (design doc §1.3); the kind bytes
  are `morps-scsv`'s `object` `KIND` constants.
- **Unproven family**, side byte `0x17`, for every digest no proof opens: the
  first byte `morps_hash::domain` leaves free, since `0x15` is its family key
  (`FAMILY`) and `0x16` its transcript chain. MORPS has yet to register it (§7).
  A side byte is not a kind byte: FIN's kind is also `0x17`, in the kind word
  of a `0x14` record.
- **Tree nodes carry no tag.** A node's payload is its four children, which
  fill all 128 bytes, under the same `0x14`. The design doc §1.3 argues why
  this is sound: every position a digest can occupy is opened under one
  schema. Depths are fixed, so a path cannot stop early or run long; a tree's
  level-0 slot holds only that tree's leaf type; each record slot holds one
  record. A node whose payload happens to end in a kind word is therefore
  never opened as a record. Kind words are needed only where one position
  can hold several types: a child proof's public digest, where one key
  verifies account and prepare proofs, and a coin ID. A separate node byte
  would be a second hash class in the prover, which the design doc rejects
  for its cost.

## 3. Trees and ledger

[`crate::ledger::tree`](../crates/core/src/ledger/tree.rs), the spec's
[trees](spec.md#trees) and [consensus](consensus.md).

- Fixed-depth 4-ary trees, each node the proven hash of its four children,
  empty positions the empty subtrees `Z_k` (design doc §1.4).
- An append tree whose root binds its count, `H_LEDGER(root ‖ N)`, is an MMR
  whose peaks are hashed into a fixed-depth tree; its frontier is part of the
  state it is appended from.
- The block leaf `H_BLOCK(window_root ‖ sigil_root ‖ height)` (design doc
  §3.1, whose `daHeight` the height is) and the ledger's capacity (§3.2).
- Prefix proofs: the paths of the older count's first free position in both
  trees (design doc §3.4).
- Indexed Merkle trees of gap leaves `H_GAP(key ‖ next)` for the window and
  the received set (design doc §4.3, §7.1). Each insert appends at the next
  free position, which the caller holds beside the root.

## 4. Records

[`AccountRecord`](../crates/core/src/state/account/account_state.rs) and the
spec's [account](spec.md#account).

| shielded_csv | compat doc |
| --- | --- |
| account identity and address (`resource::id`) | §3.2 |
| account commitment over the keys, ledger and coins records | §3.3 |
| pending tree, coin tags and finalisations | §3.4 |
| sigil digest `ξd` and sigil leaf (`claim::sigil`) | §3.5 |
| window and received set | §3.6 |

## 5. Relations

[`crate::relations`](../crates/core/src/relations/mod.rs) and
[relations](relations.md). The relations are the two proofs of the
multi-proof doc (§1–§2): the account proof `A`, made by every transition
(§2.1), and the prepare proof `P` (§1.2, §2.2). A coin is a prepare proof plus
paths, with no proof of its own (§1.3).

| Relation | compat doc | multi-proof doc |
| --- | --- | --- |
| Genesis | §4.1 | §2.1 |
| Exclude, three tiles a step | §4.2 | §2.1 |
| Send, sixteen slots | §4.3 | §2.1 |
| publication check | §4.5 | §2.2 |
| Ratchet | §4.6 | §2.1 |
| Receive | §4.9 | §2.3 |
| Prepare | — | §1.2, §2.2 |

Moving a ledger state to a ledger on one chain with it, newer or older, is the
compat doc §4.2 step 1 and §4.9 step 4.

## 6. Agreement

- The hash known answers in `crate::hash`'s tests are computed with Python's
  `hashlib`, and the proven ones equal `morps-scsv`'s (`hash::{h, node}` and
  `object::Payload::digest`).
- The empty subtrees in `crate::ledger::tree`'s tests are `morps-scsv`'s
  constants.
- Shared fixtures for the relations, run by both sides, come with the MORPS
  prover.

## 7. What the MORPS prover owes

The relations in [relations](relations.md) are what a MORPS prover must
prove, at the layouts of §2–§4. MORPS's design was written against an older
shielded_csv; these are the changes and confirmations it owes to match this
one.

**Hash**

- Register side byte `0x17` as the never-proven application family in the
  hash doc §5 and in `morps_hash::domain`. shielded_csv hashes every unproven
  string with it, payload `len_le64 ‖ data`.
- Rewrite the withdrawal commitment in the compat doc §3.9 to that format:
  shielded_csv computes `H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)` as an
  unproven hash, its payload prefixed by `len_le64` like every unproven
  string, where §3.9 writes the preimage with no length prefix, followed by
  `0x17`.
- Confirm the proven record format in the hash doc §5 (`0x14`): the bare
  128-byte payload, the kind word at bytes 120–127, a tree node as four
  children with no kind word.
- The nullifier digest is `nf = H(0x29 ‖ key)` in the unproven family
  (shielded_csv's gap-tree `key_of`), as compat doc row 7 says; MORPS never
  sees a key or a signature.

**Trees and ledger**

- Build the window at depth `D_W = 15`, not 10: the design doc §1.3 depth
  table and §4.3, and the `morps-scsv` fixtures.
- Build the window in arrival order, by inserts into an empty gap tree (the
  retained blocks oldest first, each block's nullifiers in accepted order), not
  sorted: `morps-scsv/src/tree.rs` `GapTree::sorted`, the fixtures in
  `morps-scsv/src/testing.rs`, the design doc §4.3 and the compat doc §3.6,
  whose table says consensus rebuilds it in sorted order. The absence check
  takes the gap leaf's position as witness, so the circuit is unchanged.
- Use the network's identity in the genesis block leaf's sigil-root slot,
  `H_BLOCK(W_∅ ‖ net ‖ 0)`, where the compat doc §3.1 and the design doc §3.1
  have `S_∅`. Every network's genesis `StateRoot` differs; fixtures that build
  `StateRoot::genesis()` (`morps-scsv/src/testing.rs`) must use it.
- The block leaf's height field is the block's ordinal under validator
  sequencing and the DA height under L1 sequencing. MORPS calls it `daHeight`
  (the design doc §3.1, `object::block::DA_HEIGHT`); only the name differs,
  and no constraint reads it.
- Check the circuit's capacity bounds against shielded_csv's: an append tree
  (ledger, pending, finalisations) holds at most `4^D − 1` leaves; an indexed
  tree (window, received) at most `4^D − 2` keys, the sentinel and one free
  position excluded (the design doc §3.2, `N < 4^{D_L}`, and §7.1,
  `n′ < 4^{D_R}`); the sigil tree may fill all `4^8` positions.
- An indexed-tree insert appends at the count the caller holds:
  `root_after_insert` refuses a proof whose free position is not that count,
  since the root does not bind it. The received set's insert must take its
  position from the coins record's `n` (compat doc §3.6), never from the
  witness path alone.
- Confirm the prefix proof algorithm against the design doc §3.4:
  shielded_csv's `PrefixProof` is the paths of position `N₁` in both trees and
  the newer tree's leaf there, with the older tree's slots right of the path
  empty.
- A tile names the ledger it is the newest block of (its history path with the
  right siblings emptied). shielded_csv chains a dormant account's intermediate
  Exclude ledgers this way; MORPS fixtures that build multi-step catch-ups
  (compat doc §4.2) must use the same intermediate ledgers.

**Records and transitions**

- Implement the two-proof design, multi-proof doc §0–§2 (its stage 4): the
  account proof `A` with Genesis, Send, Exclude, Ratchet and Receive, and the
  prepare proof `P` with its bit `f`, each exposing one digest. shielded_csv's
  statements carry the window `B` beside the digest and check it against the
  verifier's own; the MORPS key must fix `B` the same way.
- A coin's publication is checked against the prover's own `B`
  (`AccountProver::uniqueness_window`), never the `B` a statement carries.
- Ratchet takes the pending tree `(R, N)` of the finalisation it records from
  the state it opens, and the coins delivered under `P` open under `P`'s
  `(R, N)`. The mock relies on `P` binding the two; the MORPS Ratchet must
  either check them equal or rely on `P` explicitly (multi-proof doc §2.1).
- Genesis refuses a ledger with no block (`ℓ.N ≥ 1`), so `h(ℓ)` is defined.
- `P` with `f = true` must accept any finalisation below the count `F`, not
  only the latest (multi-proof doc §2.2): shielded_csv re-delivers old coins
  this way and keeps no proofs.
- Add no Mint transition: the MORPS prover refuses `mint`, which only
  shielded_csv's `Mock` proves. Every transition consuming an account opens its
  commitment, so a minted state carries a proof of its own.
- The sigil leaf's `sd` (bytes 32–63 of `H_SIGIL`) is the sigil's BIP340 public
  nonce, where the compat doc §3.5 has `sd = hash_bytes(vk ‖ sig)`. No
  constraint reads `sd`; only the compat doc §3.5 table and the doc of
  `morps-scsv/src/object.rs` `sigil::SD` change.
- Sigil records carry the anchor as its ledger pair: consensus computes
  `ξd = H_XI(nf ‖ cm ‖ anchor.root ‖ anchor.n)` at ingest from the signed root
  it opens against its own history (compat doc §3.5). Fixtures building sigil
  trees must use the anchor's `(root, N)`, not its signed root.
- Pending-tree capacity: shielded_csv's append tree keeps a free position, so a
  pending tree holds at most 4,080 coins (255 Sends of 16 slots), where `morps-scsv`
  `send` checks `N′ ≤ 4^{D_P}` (`morps-scsv/src/transition.rs`, compat doc
  §3.4 and §4.3). Harmless, since the native check is stricter; MORPS may keep
  it or tighten it to `N′ < 4^{D_P}`.
- The received set is keyed by the coin ID `H_SEND(tag)` itself.
- An Exclude step with fewer than three tiles is padded by repeating its first
  tile, so a gap of 0 between tiles must stay admissible in
  `0 ≤ h_j − h_{j−1} ≤ B` (compat doc §4.2).
- Fit the larger hash class in `A`: Exclude at window depth 15 is about 139
  hashes and Receive of an `f = false` coin about 159 (multi-proof doc §2.3,
  §7.2), against a class of 128.
- Drop or reserve the objects with no counterpart in shielded_csv:
  `coin_stmt` (`0x0D`), `coin` (`0x18`), `coin_id::DEP` (`0x12`) and `dep_nf`
  (`0x16`) in `morps-scsv/src/object.rs`. shielded_csv has no coin proof and no
  deposit coin; the multi-proof doc §2.1's `A.ReceiveDeposit` has no
  counterpart either.

**Prover**

- Expand all prover randomness from the 256-bit seed each prove call carries
  (`ProverSeed`); the wallet draws a fresh one from the OS for every call.
