# The MORPS proof system

shielded_csv's proven objects, trees and relations are the ones the MORPS
proof system proves, so a MORPS prover can implement
[`AccountProver`](../crates/core/src/relations/mod.rs) without changing a
byte of them. This is the one document in this repository that names the
MORPS repository, its files or its crates; code and other documents cite a
section here. It says where each layout comes from (§1–§5), how agreement is
checked (§6), what each side has to change to match the other (§7), and the
prover's interface and adapter (§8).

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
- **Unproven family**, side byte `0x17`, for every digest no proof opens:
  `morps_hash::domain::UNPROVEN`, which no MORPS crate hashes under (`0x15` is
  its family key and `0x16` its transcript chain). A side byte is not a kind
  byte: FIN's kind is also `0x17`, in the kind word of a `0x14` record.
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
| pending tree, coin seeds and finalisations | §3.4 |
| sigil digest `ξd` and sigil leaf (`claim::sigil`) | §3.5 |
| window and received set | §3.6 |

MORPS names the coin's seed ([spec](spec.md#coin)) `TAG`: the object field
at bytes 0–31 of `OUT_COIN`.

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
| ReceiveDeposit | §4.8 | — |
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
prove, at the layouts of §2–§4. These are the differences found by checking
MORPS's Shielded CSV application (on MORPS's master) against this code, by
who moves.

**MORPS, done**

- The window at depth `D_W = 15`, built in arrival order (the design doc §1.3
  and §4.3), and the network's identity in the genesis block leaf's sigil-root
  slot, `H_BLOCK(W_∅ ‖ net ‖ 0)` (the design doc §3.1). Exclude is about 136
  hashes, within `A`'s class (§8).
- Side byte `0x17` registered as the never-proven application family,
  `morps_hash::domain::UNPROVEN` (the hash doc §5). A side byte is not a kind
  byte: FIN's kind is also `0x17`.

**MORPS, owed**

- Documents only: the withdrawal commitment in the compat doc §3.9 is the
  unproven `H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)`, its payload prefixed
  by `len_le64` like every unproven string; the sigil leaf's `sd` is the
  sigil's BIP340 public nonce, not `hash_bytes(vk ‖ sig)` (compat doc §3.5,
  `object::sigil::SD`); the block leaf's `daHeight` is the block's ordinal
  under validator sequencing. No constraint reads any of them.
- Reserve or drop `coin_stmt` (`0x0D`) and `coin` (`0x18`): shielded_csv has
  no coin proof. The deposit objects stay live: `coin_id::DEP` (`0x12`),
  `dep_nf` (`0x16`) and `ReceiveDeposit` are the spec's deposit construction
  ([spec](spec.md#deposit-account)), which shielded_csv implements for the
  [genesis deposit](spec.md#genesis-deposit) (`claim::deposit`,
  `relations::state_transition::deposit`). Its `ξ_dep` known answer is
  recomputed from MORPS's reference hash at the layouts of
  `morps_scsv::transition::deposit_xi` (MORPS commit `e7b48219a`,
  `docs/wallet-integration.md` §5.2); running MORPS's own `deposit_xi` on
  those inputs is owed.
- Optional tightenings, where MORPS's circuit admits more than this code:
  ledger `N ≤ 4^16`, pending `N′ ≤ 4^6` and finalisations `F′ ≤ 4^12`, against
  `4^D − 1` here (a deposit tree, never appended to, may fill all `4^6`). The
  native checks are stricter, so nothing is admitted that should not be.

**Confirmed compatible**

The proven record format (`0x14`, the bare 128-byte payload, the kind word at
bytes 120–127, untagged 4-ary nodes); every record layout and kind byte; the
other depths; capacities of `4^D − 1` (append trees) and `4^D − 2` (indexed
trees); an indexed insert at the stored count; the prefix proof algorithm (the
design doc §3.4), a ledger's over itself included, with its full path;
`B` fixed by the key; Ratchet binding the finalisation's
`(R, N)` through `P`; Genesis's `ℓ.N ≥ 1`; `P` with `f = true` at any past
finalisation; no Mint; `ξd = H_XI(nf ‖ cm ‖ anchor.root ‖ anchor.n)`; the
received set keyed by the coin ID; three tiles a step with a gap of 0 admitted;
the `H_FIN` leaf; publication-key digests as witness values, with the wallet
and consensus computing `H(0x29 ‖ key)` outside the relations; randomness from
each call's 256-bit seed; the deposit construction (`nf_dep`, `H_DEP`, zero
constants, absent sigil fields as zero bytes, the coins' order and the
anchor `ℓ`), whose seed the circuit reads as given.

## 8. The prover

MORPS proves the two proofs as one family `{A, P}`, in crates `morps` (the
public interface: `Family`, `KeyDir`, `Prover`, `Verifier`, `morps::app`) and
`morps-scsv` (the relations), on MORPS's master.

| Proof | Mode | Children | Hash class | Statement |
| --- | --- | --- | --- | --- |
| `A` | clear | 2 | 256 | `key ‖ σ`, `σ` the account commitment |
| `P` | padded (zero knowledge) | 1 | 32 | `key ‖ σ`, `σ` the prepare digest |

Only `P` leaves its owner, inside a coin; `A` never does, so it need not be
zero knowledge. MORPS fixes `B` in the key, and `B` is to be one global
constant, so one key serves every network; the networks here still configure
it (`Consensus`), and each must use that constant. The key
arrives as bytes (`KeyDir::decode`; `for_verifier` keeps the verifier's part),
the library does no IO, and each prove call takes a 32-byte `ProverSeed`.
Proofs are opaque bytes. A coin is a [`SentCoin`](relations.md), not MORPS's
coin file (`morps_scsv::coin`), which also carried the family key: a receiver
decides a coin's `P` under the key it has loaded, and a coin made under
another key fails as an invalid proof.

A MORPS `AccountProver` lives in this repository, since MORPS cannot depend on
it, and uses only public API. It:

- wraps the proof bytes in serialisable types, and MORPS's `Prover` and
  `Verifier` in a `Clone + Eq` prover;
- decides each predecessor itself, as the trait requires (MORPS's prove
  decides no child), and maps MORPS's errors to `RelationError`;
- checks `B` against the key (`Family::check` at `Params::new(B)`);
- draws output blinds from the seed;
- supplies Genesis with the claimed state's digests and the salt for
  `H_ID`, as specified in [Genesis](spec.md#genesis);
- converts witnesses: a path's three siblings and own child into four
  children a level; `Chain` into a bit and a prefix path; `Publication` into a
  sighting; and an empty publication for a coin with `f = true`, which MORPS's
  one Receive takes for both kinds of coin.

Not yet known: whether `morps` builds for `wasm32-unknown-unknown`, its prove
time and memory there, and whether its `Prover` and `Verifier` are
`Send + Sync`, which the node's bridge needs.
