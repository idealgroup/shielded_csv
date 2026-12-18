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

MORPS is the public repository `idealgroup/MORPS`. Its Shielded CSV
documents and crates are in this repository; the other paths are in MORPS.

| Short name | Path | Covers |
| --- | --- | --- |
| hash doc | `docs/hash-function.md` | the fresh-sponge format; the domain table (§5) |
| design doc | [`docs/shielded-csv.md`](shielded-csv.md) | the application hash (§1.2), kind words and depths (§1.3), trees (§1.4), the block leaf (§3.1), capacities (§3.2), prefix proofs (§3.4), gap trees (§4.3), the received set (§7.1) |
| compat doc | [`docs/shielded-csv-compatibility.md`](shielded-csv-compatibility.md) | records (§3.1–§3.9) and transitions (§4.1–§4.9) against shielded_csv |
| multi-proof doc | `docs/multi-proof-architecture.md` (not in public MORPS) | the account and prepare proofs (§0–§2) and their costs (§7) |
| family doc | [`docs/shielded-csv-family.md`](shielded-csv-family.md) | the account and prepare proofs as the family `{A, P}` |
| `morps-scsv` | `crates/morps-scsv` | the gadgets, record layouts (`object`) and fixtures (`testing`) |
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
  by `len_le64` like every unproven string; the sigil-tree leaf
  `H_SIGIL(ξ ‖ sd ‖ publisher)` is the deposit sigil's alone, its `sd` and
  publisher zero, and a published sigil's is `H_PUBL(auth ‖ publisher ‖
  head)` (`0x46`, `object::publ`, whose head the landing reads), not
  `hash_bytes(vk ‖ sig)` (compat doc §3.5, `object::sigil::SD`); the block
  leaf's `daHeight` is the block's ordinal under validator sequencing. The
  deposit publication pins `sd` and publisher to zero
  (`gadget::published`); no constraint reads the withdrawal commitment or
  `daHeight`.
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
- An optional tightening, where MORPS's circuit admits more than ingest:
  ingest stops the ledger at `4^16 − 1` leaves (`Ledger::room`), so no
  ledger reaches `N = 4^16`, which the circuit and the native relation
  checks both admit, as every append tree's openings and prefix proofs do
  (`CountedTree`). The account trees agree: both
  sides fill the pending tree to `4^6` and the finalisations to `4^12`, and a
  deposit tree, never appended to, may fill all `4^6`.

**Confirmed compatible**

The proven record format (`0x14`, the bare 128-byte payload, the kind word at
bytes 120–127, untagged 4-ary nodes); every record layout and kind byte; the
other depths; capacities of `4^D` (the pending, finalisation and deposit
trees; the ledger's `4^16 − 1` is the tightening above) and `4^D − 2`
(indexed trees); an indexed insert at the stored count; the prefix proof algorithm (the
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

MORPS proves the two proofs as one family `{A, P}`: crate `morps` (the
public interface: `Family`, `KeyDir`, `Prover`, `Verifier`, `morps::app`), a
git dependency pinned to a commit of MORPS's main branch, and `morps-scsv`
(the relations, `crates/morps-scsv`), written over `morps::app` alone.

| Proof | Mode | Children | Hash class | Statement |
| --- | --- | --- | --- | --- |
| `A` | clear | 2 | 256 | `key ‖ σ`, `σ` the account commitment |
| `P` | padded (zero knowledge) | 1 | 32 | `key ‖ σ`, `σ` the prepare digest |

Only `P` leaves its owner, inside a coin; `A` never does, so it need not be
zero knowledge. `B` is a network parameter, not part of the key, so one
key serves every network, each at the window its `Consensus` sets. The key
arrives as bytes (`KeyDir::decode`; `for_verifier` keeps the verifier's part),
the library does no IO, and each prove call takes a 32-byte `ProverSeed`.
Proofs are opaque bytes. A coin is a [`SentCoin`](relations.md), not MORPS's
coin file (`morps_scsv::coin`), which also carried the family key: a receiver
decides a coin's `P` under the key it has loaded, and a coin made under
another key fails as an invalid proof.

The MORPS `AccountProver` is `glass_morps::MorpsProver` (`crates/morps`),
over MORPS's public API alone. It:

- is built from a key directory and the window `B`
  (`MorpsProver::new(KeyDir, B)`), MORPS's trusting setup, which reads the
  circuit from the key and builds none. `B` is the family's one network
  parameter (`morps_scsv::Network`): one key directory serves every
  window, and the setup binds the provers, the verifier and every step it
  fills to this one. Two provers are equal when their family keys and
  windows are;
- carries each proof as its proof file's bytes (`glass_morps::Proof`);
- decides each incoming coin's `P` itself (MORPS's prove decides no
  child); the account predecessor, the wallet's own, it only opens, since
  `Wallet::build` decided the stored one and each later one is its own
  proof. It checks the step and proves it, and refuses Mint;
- opens the output of each transition that changes the core by the fresh
  blind its caller hands it (`next_blind`), as `Mock` does; Exclude and
  Disprove keep their input's;
- supplies Genesis with the claimed state's ledger, first key slot
  `(nf, C)` and next slot's digest, from which MORPS computes `H_ID`
  ([MAC sigils](shielded-csv-sigil-mac.md) §6.1);
- converts each witness to MORPS's MAC layout (`glass_morps::step`): the
  account's keys, coins, history, blind, excluded point, ledger state and
  mode, its current key slot, Disprove's slots padded to its 56, and a
  prepared statement with its `Landing`, from the siblings glass-core's
  paths and frontiers hold; and refuses a step by the rule its witness
  breaks, or where MORPS's `σ` is not the statement glass-core computes for
  the claimed output; a finalised Prepare opens the current key slot but
  no MAC key, so its key is zero.

Its tests build three histories with glass-core's ledger and test helpers
(`tests/history`): uncontested, the sender then re-delivering an old
coin under a prepare proof of its finalisation, spam under the sender's nullifier in an
earlier block, and spam ahead of her sigil in its own block
([MAC sigils](shielded-csv-sigil-mac.md) §7). `tests/steps.rs` fills every
transition of each as a step against `Mock`, with no key: the step fills
exactly where `Mock` accepts, and a one-edit tamper is refused by both.
`tests/pins.rs` rebuilds each record of morps-scsv's worked history with
glass-core's functions. `tests/end_to_end.rs`, run by name, proves and
decides the three histories over a key it generates, and holds the
uncontested payees to the proofs the sender made, of her sigil and of its
finalisation.

A network names its proof system in its consensus (`ProofSystem`, the
config's `morps_key`; [consensus](consensus.md)): Mock, or MORPS under a
family key. Every binary proves and decides with
`glass_morps::network::NetworkProver`, built from the consensus and the key
directory file (`NetworkProver::new`), which is Mock or a `MorpsProver` and
refuses a directory whose family key is not the network's. Its proofs carry
their system, and a prover of one refuses the other's. The node and the CLI
read the file `morps_keys` names; the browser wallet is handed the file the
site serves at `/morps-keys.bin` (`GlassWallet.set_morps_keys`) and builds
its prover once a page. The demo, staging and Bitcoin mainnet templates pin MORPS.
A network without this setting continues to use Mock. Changing the proof
family changes the network identity. See the [staging procedure](../web/README.md)
and [mainnet runbook](../deploy/mainnet/README.md).

`glass-morps` builds for `wasm32-unknown-unknown`. MORPS's `Setup`,
`Prover` and `Verifier` are `Send + Sync`.

In the browser the wallet's module makes its proofs itself, on the page's
thread and on one thread: the module is built without wasm threads, so
MORPS's rayon runs its work on the caller. The page does not respond while
a proof is being made.
