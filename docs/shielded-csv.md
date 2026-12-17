# Shielded CSV: data structures and arithmetization

> **Before the MAC change.** This document describes the relations before
> MAC-authenticated sigils. The account's layout, the seventh transition
> (Disprove), the `next` check and the published leaf are in
> [`shielded-csv-sigil-mac.md`](shielded-csv-sigil-mac.md), which is the
> current design where the two differ.

**Status:** implemented by the `morps-scsv` crate. It restates the
Shielded CSV protocol of
[`idealgroup/shielded_csv` `docs/spec.md`](https://github.com/idealgroup/shielded_csv/blob/master/docs/spec.md)
(commit `ad8fc94`, 2026-11-09), as amended by
[`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) against
`shielded_csv` at `32c55b9`, in the form the application layer of
[`business-logic.md`](https://github.com/idealgroup/MORPS/blob/main/docs/business-logic.md) can prove. The spec is the source
of the protocol's *intent*; this document, with the byte layouts of
`shielded-csv-compatibility.md` §3 that `morps_scsv::object` cites, is
normative for *encodings*. Where the two disagree, §11 lists the
disagreement and why. How the relations are built, and the audit of the
spec's hashes, are in
[`shielded-csv-implementation.md`](shielded-csv-implementation.md).

**Scope.** Every object a proof reads or writes: its type, its byte
layout, how it is hashed, and what property the proof needs from it. The
transitions (§9) are written against these layouts, with their hash
counts. Signatures, bridge accounting, the DA layer and the wallet's
policy rules stay out of circuit and are not restated.

**The approach in one paragraph.** Every hash a proof opens is a MORPS
fresh-sponge hash (`hash-function.md` §4.1) under one new domain tag,
`APP = 0x14`, with a 128-byte payload: one permutation, and one hash
class of the proof (`hash-layout.md`), so the stack's existing
fixed-bytes claims pin its tag and padding and nothing new is needed to
prove it. Objects carry an 8-byte kind word in payload lane 15. Every
tree is a fixed-depth, 4-ary tree. The ledger is an append-only 4-ary
tree with an explicit length, so a prefix proof is two paths with shared
left siblings. Nullifier exclusion reads a gap tree, one per
window of `B` blocks, by one path and two comparisons; the same gap tree
holds an account's received coins. Outgoing coins are a pending tree of
the coins sent since the last finalisation, and a history tree with one
leaf a finalisation. An account is a node over three records and a
blinder, so a transition hashes only the records it changes. The largest
transition costs 124 permutations, inside a class of 128 instances.

---

## 1. Conventions

### 1.1 Scalar types

| type | width | encoding | in circuit |
| --- | --- | --- | --- |
| `u64` | 8 bytes | little-endian, one Keccak lane | 64 committed bits (or tile bits when it sits in a preimage) |
| `Amount` | `u64` | bits 51–63 zero, at most `MAX_MONEY` | a linear check and one 51-bit comparison (§1.5) |
| `Nf` | 32 bytes | a digest of a verification key (§4.1); four lanes | 256 bits |
| `Digest` | 32 bytes | a SHA3-256 output, or a constant; four lanes | 256 bits |
| `Blind` | 32 bytes, or 16 where stated | uniform random | unconstrained bits |
| `Kind` | 8 bytes | §1.3 | constant, pinned by one packed row |

All integers are unsigned. **Order:** where 32-byte keys are compared or
sorted (`Nf`, coin IDs), the order is byte-lexicographic: byte 0 is most
significant, as Rust's `Ord` on `[u8; 32]`, by which consensus sorts. In
circuit this only relabels bits (`gadget::lex`). Integer fields are
lane-aligned (offset a multiple of 8), digests are 4-lane-aligned (offset a
multiple of 32), as `hash-layout.md` §0's lane rule asks, so a field of a
preimage is directly a run of tile bits, with no shifting.

**`MAX_MONEY = 21·10^14`**, shielded_csv's constant: 21·10^6 BTC in
satoshis. It is below 2^51 ≈ 2.25·10^15, so an amount is 51 bits, and
"`x ≤ MAX_MONEY`" is the linear statement "bits 51–63 of `x` are zero"
plus one 51-bit comparison with the constant (`gadget::money`).

### 1.2 The hash

$$ \mathsf{H}(m) \;=\; \mathrm{SHA3\text{-}256}\big(\mathsf{framed}(\mathtt{APP}, m, -)\big), \qquad |m| = 128,\quad \mathtt{APP} = \mathtt{0x14} , $$

with `framed` the fresh-sponge format of `hash-function.md` §4.1,
implemented by `morps_hash::Framed`. With a 128-byte payload it is one
block:

| lanes | bytes | holds | pinned by |
| --- | --- | --- | --- |
| 0–15 | 0–127 | payload `m` | the business logic's rows |
| 16 | 128 | tag `0x14` (§4.1 rule 2) | the lane-16 fixed-bytes claim |
| 16 | 129 | `0x06` (rule 3, the tag being the message's last byte) | the lane-16 fixed-bytes claim |
| 16 | 130–134 | zero | the lane-16 fixed-bytes claim |
| 16 | 135 | `0x80` | the lane-16 fixed-bytes claim |
| 17–24 | — | zero capacity | the capacity fixed-bytes claim |

This is `morps_hash::hash_leaf` with the tag `0x14` in place of `0x10`:
a genuine SHA3-256 output, one permutation.

**Why exactly this format.** A proof proves its hashes as classes of
the instance axis, and a class is `HashClass { hashes, payload_len, tag,
salt }` (`morps_iop::keccak::sponge`): **one tag per class**. Every app hash
is therefore one class, `{ n, 128, 0x14, Unsalted }`:

- its lane 16 is the class constant `c` of `hash-layout.md` §8.2, its
  capacity zero: both pinned by the fixed-bytes claims that already pin
  every fresh-sponge class;
- its block 0 has all 16 payload lanes live (`hash-layout.md` §8.1), no
  tail (the payload fills the block), no shift (one block);
- one class is one aligned window and one pair of tiles
  (`App.Preimages`, `App.Digests`), so the accessor closed forms, the
  largest cost a class adds to a proof's tape, are paid once.

A second tag would be a second class: a second window and two more
tiles. So **domain separation between object kinds lives in the payload,
not in lane 16**: the kind word of §1.3.

**Separation from the stack's own hashes** is the tag: `0x14` is a free
fresh-sponge byte (`hash-function.md` §5: `0x10`–`0x13` are taken, `0x20`
reserved), registered in `morps_hash::domain` as `APPLICATION`.
Reusing `0x10` (`hash_leaf`) would also be one class, but would make an
application digest and a PCS leaf of 128 payload bytes the same function.

**No salt.** The format's salt (rule 4) needs four blocks. Hiding comes
from blinders in the payload (§5), which cost no block.

**Fixed length.** §4.1 warns that a single-block payload and its zero
extension hash equal. Every app payload is exactly 128 bytes, unused
bytes explicitly zero, so no call site admits two lengths.

**Out-of-circuit hashes** (consensus and wallet only) keep shielded_csv's
own formats (`shielded-csv-compatibility.md` §1.2): the nullifier
`H_nf(vk)` (§4.1), the sigil's `sd` (§4.2), seed derivations and signing
messages. A proof sees their outputs only as opaque 32-byte values.

### 1.3 Kind word and depths

**Kind word.** An object that needs a type puts it in payload bytes
120–127 (lane 15):

| byte | 120 | 121 | 122 | 123 | 124 | 125 | 126 | 127 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| value | `0x53` | `0x43` | `0x53` | `0x56` | version `0` | `0` | `0` | kind `k` |

(`"SCSV"`, then the version, then the kind.) Writing `H_k(m)` for the
hash of a payload whose lane 15 is kind `k`'s word:

| `k` | name | object | § | needed for soundness |
| --- | --- | --- | --- | --- |
| `0x01` | `LEDGER` | ledger digest (out of circuit) | 3.3 | — |
| `0x02` | `BLOCK` | ledger leaf | 3.1 | — |
| `0x03` | `SIGIL` | sigil-tree leaf | 4.2 | — |
| `0x04` | `GAP` | gap-tree leaf: window and received set | 4.3 | — |
| `0x05` | `ACCOUNT` | state commitment | 5.3 | **yes** |
| `0x06` | `KEYS` | keys record | 5.3 | — |
| `0x07` | `LEDGER_REC` | ledger record | 5.3 | — |
| `0x08` | `ID` | account ID | 5.1 | — |
| `0x09` | `ADDRESS` | address | 5.2 | — |
| `0x0A` | `OUT_COIN` | outgoing-coin leaf | 6.1 | — |
| `0x0D` | `COIN_STMT` | retired by D353, its number not reused | — | — |
| `0x0E` | `COINS_REC` | coins record | 5.3 | — |
| `0x11` | `SEND` | coin ID of a sent coin | 6.3 | **yes** |
| `0x12` | `DEP` | coin ID of a deposit coin | 6.3 | **yes** |
| `0x13` | `XI` | sigil digest | 4.2 | — |
| `0x14` | `PREP` | prepared sigil statement | 8.2 | **yes** |
| `0x16` | `DEP_NF` | deposit nullifier | 6.4 | — |
| `0x17` | `FIN` | finalisation: a history leaf, and a `P` statement | 6.2 | **yes** |
| `0x18` | `COIN` | retired by D353, its number not reused | — | — |

The kind bytes are `morps_scsv::object`'s `KIND` constants. A tree node
carries no kind word because its payload is full (four digests).

**When a kind is needed.** Collision resistance alone makes every
opening of a digest return the preimage that produced it, *provided each
position a digest can occupy is always opened under one schema*. Every
position here is so bound: a tree's level-0 slot holds that tree's leaf
type and nothing else (depths are fixed, so no path can stop early or
run long), a record slot of the account node holds that record, and so
on. There are two exceptions. A **child's public state**: a `P`
statement `σ_1` is a `PREP` or a `FIN` payload, and Receive's bit `f` is
its kind ([`shielded-csv-relations.md`](shielded-csv-relations.md) §2.5),
so the kind word is what keeps one from opening as the other, and as an
`ACCOUNT`. A **coin ID** is `H_SEND(tag)` or `H_DEP(tag)`
over the same 32-byte tag, and the kind is what keeps a sent coin from
carrying a deposit's ID (§6.3). The other kinds are hygiene: they make
every app digest self-describing at no cost (a constant lane, pinned by
half a packed row).

**Depths.** Trees are 4-ary; a tree of depth `D` holds `4^D` leaves:

| tree | depth | capacity | built by |
| --- | --- | --- | --- |
| ledger | `D_L = 16` | 2^32 blocks | consensus |
| window | `D_W = 15` | 4^15 − 2 nullifiers per window | consensus |
| sigil | `D_S = 8` | 2^16 sigils per block | consensus |
| pending | `D_P = 6` | 4,096 coins between finalisations; 4,096 deposit coins per block | account; consensus for deposits |
| history | `D_H = 12` | 2^24 finalisations | account |
| received | `D_R = 12` | 2^24 − 1 coins received | account |

The depths are parameters of the key (they fix the circuit's shape).
The window's is the wallet's consensus format (`shielded_csv`'s
`WINDOW_DEPTH`, D364): a window of `B` blocks of up to 4^8 sigils each
needs a depth of at least

$$ 8 + \log_4 B , $$

so `D_W = 15` admits `B` up to 4^7 = 16,384. The other values are
proposals. Consensus must refuse a block that would exceed a consensus
tree's capacity; an account at capacity must migrate (§11, item 13).

**Tiles and batches per transition.** `Exclude` (§9.2) opens a constant
`k = 3` tiles (`TILES`), also a parameter of the key. It is the largest
`k` that fits a class of 128 instances. `Send` (§9.3) appends a constant
16 coins (`COINS`), a subtree of height `BATCH_HEIGHT = 2`.

### 1.4 Trees

A tree of depth `D` has leaves at level 0 and its root at level `D`. A
node at level `k ≥ 1` is

$$ \mathsf{node}(c_0, c_1, c_2, c_3) \;=\; \mathsf{H}\big(c_0 \Vert c_1 \Vert c_2 \Vert c_3\big), $$

children in lanes 0–3, 4–7, 8–11, 12–15. Leaf `i` sits under digit
`d_k(i) = (i ≫ 2(k−1)) & 3` at level `k`: **LSB-first**, the bits of the
index read two at a time from the bottom, as MORPS's own Merkle
selection does. The empty leaf is the constant `Z_0 = 0^{32}` (no SHA3
output equals it except with probability 2^-256), and

$$ Z_k = \mathsf{node}(Z_{k-1}, Z_{k-1}, Z_{k-1}, Z_{k-1}) , $$

public constants of the key. One node function serves every tree and
level: depths are fixed, so a level is a position, not a type (§1.3).

**Why arity 4.** Permutations are the expensive resource (§10.2); rows
are cheap. Four 32-byte children fill exactly the 128 payload bytes, so a
4-ary path costs `D` permutations where a binary path of the same
capacity costs `2D`. Its selection costs 8 packed rows a level instead of
2 a binary level (§1.5), which is noise beside a permutation. A binary
tree would be `hash_node`'s 64-byte payload: still the same format, but a
second class.

### 1.5 Gadgets

The business logic's rows (`business-logic.md` §6) are R1CS rows over
`F₂¹²⁸` whose atoms are committed bits and tile bits. Costs below are in
committed bits, AND rows (one per bit) and packed rows (128 linear bit
constraints each).

**Boolean-scaled packing.** Products of two general forms do not pack,
but they do when one factor is a single bit (`business-logic.md` §6.1): for
`s ∈ {0,1}`,

$$ s \cdot \sum_u x^u (a_u + b_u) = 0 \iff s = 0 \ \text{or}\ a = b , $$

because `s·Σ x^u v_u = Σ x^u (s·v_u)` and `x^u` is an `F₂`-basis. So
"if `s` then the 128-bit words `a` and `b` agree" is **one** row with `A =
s` (a bit, or an `F₂`-sum of bits that is itself a bit), `B` the packed
difference, `C = 0`.

| gadget | committed bits | AND rows | packed rows |
| --- | --- | --- | --- |
| equality of two 256-bit values, or with a constant | 0 | 0 | 2 |
| a hash's kind word and zero fill | 0 | 0 | part of one |
| `u64` add / sub with no overflow, `a ≤ b` | 64 | 64 | 0 |
| `Amount` range check | 51 | 51 | 13 bits of one packed row |
| `w`-bit `a < b` | `w` | `w` | 0 |
| one-hot of a base-4 digit `(b_0, b_1)` | 1 (`b_0 b_1`) | 1 | 0 |
| path step: selected slot = current digest | 1 | 1 | 8 |
| update step: two paths, equal siblings | 1 | 1 | 24 |
| prefix step (§3.4) | 1 | 1 | 28 |
| 2-way mux of a 256-bit value by one bit | 0 | 0 | 4 (a conditional equality per branch) |

A hash's lane 16 and capacity cost the business logic nothing: the
proof's fixed-bytes claims pin them for the whole class (§1.2).

The digit one-hot is `e_3 = b_0 b_1` (the one AND), `e_2 = b_1 + e_3`,
`e_1 = b_0 + e_3`, `e_0 = 1 + b_0 + b_1 + e_3`: every `e_j`, and every
sum of them, is a bit. A **path step** at level `k` reads the node's
preimage slots `S_0…S_3` from the tile and the current digest `v` (a leaf
digest, or the level below's output digest), and asserts
`e_j · (S_j + v) = 0` for `j < 4`, two packed rows each. The unselected
slots are the siblings: unconstrained tile bits, never committed
separately (the sibling rule of MORPS's own Merkle selection). A path
of depth `D` from leaf digest `ℓ` to root `R` at index `i` is written

$$ \mathsf{path}(\ell, i) = R , $$

and costs `D` permutations, `D` AND rows and `8D` packed rows, with the
digits of `i` its committed index bits (for an index that is itself a
committed `u64`, they are its low `2D` bits; its high bits are zero, a
linear check).

An **update** proves that one leaf changed from `ℓ` to `ℓ′` at index `i`
and nothing else did: two paths at the same index whose unselected slots
are equal level by level, `(1 + e_j)·(S_j + S′_j) = 0`.

$$ \mathsf{update}(R, \ell, R', \ell', i) $$

costs `2D` permutations. **Append** at index `n` is an update from
`ℓ = Z_0`. A **batch append** of a subtree of height `t` at subtree index
`m` is an update from `Z_t` over the `D − t` levels above it (§9.3).

---

## 2. Objects at a glance

| object | type | where | hashed as |
| --- | --- | --- | --- |
| nullifier | `Nf` | keys record, sigil digest, window tree | out of circuit from the verification key (§4.1) |
| ledger reference | `LedgerRef = (N: u64, root: Digest)` | ledger record, ID, sigil digest, finalisation, coin body | — (the digest is §3.3) |
| block leaf | `Digest` | ledger tree | `H_BLOCK` (§3.1) |
| sigil digest | `Digest` | sigil leaf, prepared statement | `H_XI` (§4.2) |
| sigil leaf | `Digest` | sigil tree | `H_SIGIL` (§4.2) |
| gap leaf | `Digest` | window tree, received tree | `H_GAP` (§4.3) |
| account ID | `Digest` | keys record | `H_ID` (§5.1) |
| address | `Digest` | outgoing-coin leaf, coin body | `H_ADDRESS` (§5.2) |
| state commitment | `Digest` | sigil digest, account proof's public state | `H_ACCOUNT` (§5.3) |
| outgoing coin | `Digest` | pending tree | `H_OUT_COIN` (§6.1) |
| finalisation | `Digest` | history tree | `H_FIN` (§6.2) |
| coin ID | `Digest` | coin body, received tree | `H_SEND` or `H_DEP` of the coin's tag (§6.3) |
| deposit nullifier | `Nf` | deposit account | `H_DEP_NF` (§6.4) |
| coin body | `Digest` | coin statement | `H_COIN` (§8.1) |
| prepared or finalised statement | `Digest` | `P`'s public state | `H_PREP` or `H_FIN` (§8) |
| prepared statement | `Digest` | a finalising `Exclude`'s public state | `H_PREP` (§8.2) |

In every layout below, bytes not listed are zero, and "kind" is bytes
120–127 holding §1.3's kind word.

---

## 3. Ledger

### 3.1 Block leaf

One per Shielded CSV block, at index = Shielded CSV height.

| bytes | field | type |
| --- | --- | --- |
| 0–31 | `windowRoot` | `Digest`: window tree after this block (§4.3) |
| 32–63 | `sigilRoot` | `Digest`: this block's sigil tree (§4.2) |
| 64–71 | `daHeight` | `u64` |
| 120–127 | kind `BLOCK` | |

The genesis leaf (index 0) has `daHeight = 0`, the empty window
`windowRoot = W_∅` (§4.3), and the network's identity `net` in the
`sigilRoot` slot, as the wallet's `genesis_leaf` builds it:
`H_BLOCK(W_∅ ‖ net ‖ 0)`. So each network has its own genesis ledger. No
relation reads the leaf's fields as constants (`Genesis` takes any
ledger), so the identity changes no row; the worked history
(`morps_scsv::testing`) uses `NETWORK = 0x4e^{32}`.

### 3.2 Ledger tree

The ledger is a 4-ary tree of depth `D_L` over the block leaves, indices
`[0, N)` occupied and `[N, 4^{D_L})` empty (`Z_0`). Its state is

$$ \mathsf{LedgerRef} = (N, \mathsf{root}), \qquad h(\mathsf{LedgerRef}) = N - 1 , $$

with `1 ≤ N < 4^{D_L}`. This replaces the spec's MMR: an MMR's peak
count is the popcount of `N`, so its proofs have a data-dependent shape;
a fixed-depth tree with an explicit length has one shape, and the same
append-only and prefix properties.

### 3.3 Ledger digest

What the validator signs, what a sigil names as its anchor, and the
public name of a ledger root everywhere outside a proof:

| bytes | field |
| --- | --- |
| 0–31 | `root` |
| 32–39 | `N` |
| 120–127 | kind `LEDGER` |

Inside proofs every object carries the `LedgerRef` itself, so no
transition hashes a ledger digest. A sigil carries its anchor on the wire
as this digest, and consensus opens it to the pair when it builds the
sigil digest (§4.2).

### 3.4 Prefix proof

`prefix(L₁, L₂)` proves that `L₁ = (N₁, R₁)` is a prefix of `L₂ = (N₂, R₂)`:
the tree under `R₂` agrees with the tree under `R₁` on `[0, N₁)`, and the
tree under `R₁` is empty from `N₁` on. Reflexive (`L₁ = L₂` passes).

Take the path to index `p = N₁`, the first empty position of the old
tree. At level `k` with digit `d = d_k(p)`, the slots left of `d` are
complete subtrees of `[0, N₁)`; the slots right of `d` are empty in the
old tree. So with old and new preimage slots `S_j`, `S′_j` and current
digests `v_k`, `v′_k`:

| slots | constraint | selector (a bit) |
| --- | --- | --- |
| `j = d` | `S_j = v_{k-1}`, `S′_j = v′_{k-1}` | `e_j` |
| `j < d` | `S_j = S′_j` (shared left siblings) | `lt_j = [j < d]` |
| `j > d` | `S_j = Z_{k-1}` (old tree empty) | `gt_j = 1 + lt_j + e_j` |

with `v_0 = Z_0`, `v′_0` free, `v_{D_L} = R₁`, `v′_{D_L} = R₂`, and
`lt_0 = 1 + e_0`, `lt_1 = b_1`, `lt_2 = e_3`, `lt_3 = 0`. Plus
`N₁ ≤ N₂` (64 AND rows). Cost: `2 D_L = 32` permutations.

**Soundness.** `[0, N₁)` is the disjoint union of the left-slot subtrees
along the path (the base-4 expansion of `N₁`), so equal left slots and
the collision resistance of `node` force the two trees to agree there;
right slots pinned to `Z` and `v_0 = Z_0` force the old tree empty from
`N₁`. If `R₂` is a consensus root, `R₁` is therefore the unique root of
its first `N₁` blocks. The relation is transitive.

A prefix proof does not tie `N₂` to `R₂`. That is bound where the reference
is next used: a later `prefix` from it forces its tree empty from `N₂`,
`newest` places a block at `N₂ − 1`, and a wallet authenticates the pair as
the ledger digest of §3.3. A false length cannot be extended past a real
ledger, since the shared left slots would need empty positions to hold blocks.

### 3.5 Newest leaf

`newest(L, blockLeaf)`: `path(blockLeaf, N − 1) = root`. Index `N − 1`
is a committed `u64` tied to `N` by one decrement (`2 D_L` AND rows).
`D_L + 1` permutations with the block leaf's own hash.

**Requires.** (L1) append-only, extensible: a consensus root at `N₂`
determines the root at every `N₁ ≤ N₂`; (L2) succinct prefix proofs; (L3)
position binding: a block leaf opens at its height and nowhere else; (L4)
`h(L)` readable from `L`. All four hold by §3.2–§3.5. The tree does not
provide consensus validity: a root is trusted because a wallet
authenticated it (validator signature, out of circuit) or because it is a
prefix of one so authenticated (§10.4).

---

## 4. Nullifiers, sigils and the window

### 4.1 Nullifier

A sigil carries a verification key `vk` of a signature scheme that no
relation looks inside. Proofs see only

$$ \mathsf{nf} = \mathsf{H}_{\mathsf{nf}}(vk) , $$

a 32-byte digest computed by consensus and by the wallet, never in
circuit; with BIP340, `H_nf` is shielded_csv's `key_of`
(`shielded-csv-compatibility.md` §3.5). Consensus refuses
`nf ∈ {0^{32}, 1^{256}}`, the sentinels of §4.3.

**Requires.** Second-preimage resistance of `H_nf`, for liveness only:
two keys with one `nf` make the later unusable, and a griefer would have
to hit an `nf` that stays private until it is published. Collision
resistance is *not* needed for soundness: a double publication under one
key is one `nf` twice, which exclusion catches. `nf` binds `vk` through
preimage resistance, so a sigil's `nf` names its signing key. The scheme
must be unforgeable under chosen messages and usable more than once: a
wallet signs a replacement sigil with the same key when an anchor expires.

### 4.2 Sigil tree

Per block, a 4-ary tree of depth `D_S` over the block's accepted sigils
in accepted order, empty positions `Z_0`. An empty block's tree is
`S_∅ = Z_{D_S}`. Leaf `j` is

$$ \mathsf{H}_{\mathtt{SIGIL}}(\xi_d \Vert sd \Vert \mathsf{publisher}), \qquad \xi_d = \mathsf{H}_{\mathtt{XI}}(\mathsf{nf} \Vert \mathsf{cm} \Vert \mathsf{anchor}) , $$

where the **sigil digest** `ξd` names the sigil's nullifier, the state
commitment it publishes and its anchor as a pair `(root, N)`, and `sd` is
a digest of the key and the signature, computed by consensus. The
layouts are `shielded-csv-compatibility.md` §3.5 (`object::{xi, sigil}`).

A proof that opens a leaf takes `sd` and `publisher` as free witness: it
names a sigil by `ξd` alone, never by its signature
(`shielded-csv-compatibility.md` §3.5 gives why). Because the anchor is in
`ξd`, the finalising `Exclude` fixes it in circuit (§9.2). A deposit
sigil has `sd` and `publisher` zero (§6.4).

**Requires.** (S1) publication membership: a sigil digest is in block `n`
iff a path opens a leaf over it under that block's `sigilRoot`; (S2)
consensus accepts at most one sigil per `nf` in a nullifier window
(§4.3), so two leaves with one `ξd` are the same finalisation of the
same state. The sigil anchor's validity and the signature are
consensus's business (§11, item 9).

### 4.3 Window tree

At height `h`, the set `𝒩_h` of nullifiers accepted in blocks
`(h − B, h]`, an indexed tree of gaps with sentinels `k_0 = 0^{32}` and
`1^{256}`. A leaf is the gap

$$ \mathsf{H}_{\mathtt{GAP}}(\mathsf{key} \Vert \mathsf{next}) , $$

`key` at bytes 0–31 and `next` at 32–63, between keys adjacent in the
byte-lexicographic order (§1.1), in a 4-ary tree of depth `D_W`. The tree
is built in **arrival order** by inserts into `W_∅`, the tree of the one
gap `(0^{32}, 1^{256})` at index 0: the retained blocks oldest first, each
block's nullifiers in accepted order. An insert of `x` into gap
`(k, next)` rewrites that leaf to `(k, x)` and appends `(x, next)` at the
count, the first empty position, as the wallet's indexed tree does. So
`m` keys fill positions `0..=m`, and the leaves are not in key order. The
same leaf and tree type (`tree::GapTree`) hold an account's received set
(§7.1).

**Non-membership.** `absent(nf, windowRoot)`:
`path(H_GAP(key ‖ next), j) = windowRoot` and `key < nf < next`. Cost:
`D_W + 1 = 16` permutations and two 256-bit comparisons (512 AND rows).
The gap's index `j` is a free witness, so the check does not depend on
the order the tree was built in.

**Requires.** (W1) the leaves partition the 32-byte keys minus `𝒩_h`
into gaps, so every absent `nf` has exactly one witness gap and no
present `nf` has one; (W2) the root is committed per height in the block
leaf, so a gap is authenticated by the ledger; (W3) consensus updates
the tree each block (`D_W + 1` hashes an insert). W1 holds for an
arrival-order tree as for a sorted one: every insert splits one gap in
two. Consensus's own uniqueness check reads the same set.

### 4.4 Sorted gaps against a sparse Merkle tree

The spec's window set is an SMT keyed by the 32-byte public key. Even
as a 4-ary tree it has depth 128 over 32-byte keys: 128 permutations per
non-membership, against 16 here plus 512 AND rows. A permutation is
~4·10^4 χ ANDs in the chain, so the comparisons are noise beside it:
**gaps are about eight times cheaper**. The SMT's advantage, delete, is
consensus-side only, and an insert per nullifier is cheap (W3).

**Per block or per window.** A window tile covers `B` blocks for
16 + 17 = 33 permutations (§9.2), so a dormant account's exclusion scales
as `⌈T / B⌉` tiles instead of `T`. Per-block exclusion would need a sigil
tree sorted by `nf`, with gaps; the sigil tree is in accepted order
(§4.2), so the window tree is the only exclusion surface.

### 4.5 Publication check

`Ratchet`, `CoinProof` and `DepositCoin` place a sigil digest `ξd` in the
ledger with one gadget (`gadget::published`, `gadget::publication`;
`shielded-csv-compatibility.md` §4.5). With `ℓ_t` the anchor in `ξd`:

1. a sigil leaf over `ξd`, with `sd` and `publisher` free, opens at index
   `j` under a block leaf's `sigilRoot` (`D_S + 1` permutations);
2. `newest(ℓ_pub, blockLeaf)` (§3.5), with `ℓ_pub` free witness: the block
   is the newest of the publication ledger, at height `n = ℓ_pub.N − 1`
   (`D_L + 1`);
3. `prefix(ℓ_t, ℓ_pub)` and `ℓ_t.N < ℓ_pub.N ≤ ℓ_t.N + B` (`2 D_L`).

`published` is steps 1 and 2, 26 permutations, and returns `ℓ_pub`;
`publication` adds step 3, 58 permutations in all. `DepositCoin` runs
`published` alone (§9.6).

**Requires.** Steps 1 and 2 make `ξd` a sigil of block `n`; step 3 puts
that block on the anchor's chain within `B` blocks after it. The anchor's
exclusion (§9.2) covers the blocks through `h(ℓ_t)`, and consensus's
window at `n` covers the rest.

---

## 5. Account

### 5.1 Account ID

$$ \mathsf{id} = \mathsf{H}_{\mathtt{ID}}(\ell.\mathsf{root} \Vert \mathsf{nf}_0 \Vert \mathsf{salt} \Vert \ell.N) , $$

with `ℓ` the genesis ledger, `nf_0` the first nullifier and `salt` a
32-byte `Blind` (layout: `shielded-csv-compatibility.md` §3.2, `object::id`).

**Requires.** (I1) binding of `(ℓ, nf_0)`: collision resistance of
SHA3-256 (128-bit); (I2) hiding of `id` from the public `nf_0` and the
public roots: the 256-bit salt.

### 5.2 Address

| bytes | field |
| --- | --- |
| 0–31 | `id` |
| 32–63 | `r` (`Blind`) |
| 120–127 | kind `ADDRESS` |

`addr = H_ADDRESS(·)`, 256 bits. Diversified addresses are fresh `r`.
**Requires.** (A1) binding: collision resistance at 256 bits of output,
so the spec's "addresses must be collision resistant" is met with
128-bit security; (A2) hiding of `id` and unlinkability across `r`: the
256-bit blinder. A recipient proves `c.recipient` opens to its `id` with
one permutation.

### 5.3 State commitment

The state is a node over three records and a blinder:

| bytes | field | type |
| --- | --- | --- |
| 0–31 | `keys` | `Digest`: keys record |
| 32–63 | `ledger` | `Digest`: ledger record |
| 64–95 | `coins` | `Digest`: coins record |
| 96–111 | `r` | `Blind` (16 bytes) |
| 120–127 | kind `ACCOUNT` | |

$$ \mathsf{cm}(\sigma) = \mathsf{H}_{\mathtt{ACCOUNT}}(\mathsf{keys} \Vert \mathsf{ledger} \Vert \mathsf{coins} \Vert r) . $$

The blinder is 128 bits because the kind word takes the last lane;
128-bit hiding matches the hash's 128-bit collision security.

**The records** (layouts: `shielded-csv-compatibility.md` §3.3,
`object::{keys, ledger, coins}`), each 120 bytes before its kind word:

- **keys** `(id, nf_cur, nf_next)`: the identity, the nullifier of the next
  publication, and the one that replaces it at the next `Ratchet`;
- **ledger** `(ledger_state, anchor, history)`, three `(root, N)` pairs:
  the newest ledger the account has followed, the ledger through which
  `nf_cur` is proven unpublished, and the history tree of finalisations
  (§6.2) with its count `F`;
- **coins** `(received, pending, balance)`: the received gap tree
  `(root, n)` (§7.1), the pending tree `(R, N)` of the coins sent since the
  last finalisation (§6.1), and the balance.

The spec's `finalisedIndex` is gone: everything in the history tree is
finalised and everything in the pending tree is not (§6).

**The anchor.** Every account holds the invariant of
`shielded-csv-compatibility.md` §3.3: `nf_cur` is absent from every block
after the account's last finalisation up to and including `h(anchor)`, and
`anchor` is a prefix of `ledger_state`. `Genesis` and `Ratchet` set
`anchor = ledger_state`, `Exclude` moves the anchor forward (§9.2), and
`Receive` moves `ledger_state` only. The anchor is private.

**Why a node of records.** A transition opens `cm` (one permutation) and
the records it reads; an unchanged record's digest is carried into the
new top node by a linear equality, never re-hashed. `Send` touches the
coins record only; `Exclude` changes the ledger record only.

**Requires.** (C1) binding of the full state: collision resistance
through the two-level hash; (C2) hiding: `r` is fresh per state (the
prover's choice, unconstrained); the records are deterministic but appear
only inside the node; (C3) type separation: the `ACCOUNT` kind word makes
an account commitment distinct from a prepared or finalised statement
(§8), which with the roles keeps each slot's state to its kind (§10.1).

---

## 6. Outgoing coins

Two trees. `Send` (§9.3) appends batches of coins to the **pending
tree**; `Ratchet` (§9.4) appends one leaf to the **history tree**,
recording the pending tree and the ledger root it was published under,
then empties the pending tree. A coin proof reads the pending tree through
the prepared statement (§8.2), never through the sender's account.

**The flow.** `shielded-csv-compatibility.md` §4 ("A payment") gives the
order: `Send` as often as the payment needs, `Exclude` to the tip with the
last run finalising, sign and publish the sigil it names, then `CoinProof`
by each payee and `Ratchet` by the sender, in either order. Everything run
before the finalising `Exclude` is part of the state its sigil commits
to. A publication delayed past the `B`-block bound is retried by another
finalising `Exclude` from the account proof before the first; the coins
are already in the account.

### 6.1 Outgoing-coin leaf and the pending tree

| bytes | field | type |
| --- | --- | --- |
| 0–31 | `tag` | `Digest`: free, chosen by the sender (§6.3) |
| 32–63 | `recipient` | `Digest` (an address) |
| 64–71 | `value` | `Amount` |
| 120–127 | kind `OUT_COIN` | |

`outLeaf = H_OUT_COIN(·)`. The pending tree is a 4-ary tree of depth
`D_P` with a count `N`: leaves `[0, N)` are the coins sent since the last
finalisation, in sending order, and `N` is a multiple of 16 because
`Send` appends whole batches. Empty: `(Z_{D_P}, 0)`. A batch of fewer
than 16 coins fills its remaining slots with **fillers**: value 0,
recipient `0^{32}` and tag `0^{32}`. No address hashes to zero, so a
filler is never received, and every slot is an ordinary leaf, with no
enable bits to gate. This is the spec's immutable outgoing leaf
`(tag, value, recipient)`.

### 6.2 Finalisation leaf and the history tree

$$ \mathsf{finLeaf} = \mathsf{H}_{\mathtt{FIN}}(R \Vert \ell_{\mathsf{pub}}.\mathsf{root} \Vert N \Vert \ell_{\mathsf{pub}}.N) , $$

the pending tree `(R, N)` a sigil finalised and the publication root
`ℓ_pub` it was published under (layout: `shielded-csv-compatibility.md`
§3.4, `object::fin`). `Ratchet` appends it at index `F` of a 4-ary tree of
depth `D_H` and sets `F += 1`. Empty: `(Z_{D_H}, 0)`. So the account
commits to every coin it sent and to the root each batch was finalised
under. No transition reads the history; `shielded-csv-compatibility.md`
§3.4 names the relations it is kept for.

### 6.3 Coin ID

A coin's ID is derived in the coin proof from its tag, as the spec has it:

$$ \mathsf{coinID} = \mathsf{H}_{\mathtt{SEND}}(\mathsf{tag}) \ \text{for a sent coin}, \qquad \mathsf{coinID} = \mathsf{H}_{\mathtt{DEP}}(\mathsf{tag}) \ \text{for a deposit coin} , $$

the tag at bytes 0–31 (`object::coin_id`). The tag is free: `Send` takes
it as witness and no proof checks how it was made; the shielded_csv
wallet computes it as `coin_identifier` (`shielded-csv-compatibility.md`
§3.4). `CoinProof` and `DepositCoin` each hash it under their own kind,
one permutation, and `Receive` checks only that the ID is absent from the
recipient's set (§7.1).

What the protocol needs from the ID is the spec's: **unique among the
coins one recipient consumes**, which `Receive`'s non-membership enforces
by construction. Two coins with one ID cannot both be credited, so a
duplicate is a loss to whoever caused it, and avoiding it is wallet
policy: one tag a coin. The two kinds make the sent and deposit IDs
disjoint, so no sender can pre-empt a pending deposit by sending its
recipient a coin under the deposit's ID. An ID is a hash output, so it
meets a gap-tree sentinel (§4.3) only with negligible probability.

**Requires.** (O1) append-only, leaves immutable until finalisation;
(O2) membership of a coin in the `(R, N)` that a published sigil
finalised, with the root it was published under. Both by §1.5 and §4.5;
the publication root is what gives every proof of one coin the same
statement.

This changes the spec (§11, items 4–5): no `finalisedIndex`, and the
coin's anchor is the publication root of the sigil that finalised it,
fixed forever, rather than the sender's current anchor.

### 6.4 Deposit coins

A DA block with deposit outputs produces one deposit account and one
deposit sigil, both computed by consensus from L1
(`shielded-csv-compatibility.md` §4.8).

A **deposit coin** is an outgoing-coin leaf (§6.1) whose `recipient` is
the 32-byte address of the transaction's `OP_RETURN` and whose `value` is
the output's satoshis; its tag is fixed by consensus, and its ID is
`H_DEP(tag)` (§6.3). The block's deposit coins, in (transaction index,
`vout`) order, form a pending tree `(R, N)` of depth `D_P`. With `ℓ` the
ledger the deposit sigil is anchored at:

- the deposit nullifier is `nf_dep = H_DEP_NF(ℓ.root ‖ ℓ.N)`, the root at
  bytes 0–31 and the count at 32–39, the whole digest (`object::dep_nf`);
- the deposit account `Σ_dep` is the account `Genesis` builds (§9.1) at
  `ℓ` with `nf_0 = nf_dep`, the salt, `nf_next` and the blinder zero, and
  the deposit coins as its pending tree `(R, N)`;
- the deposit sigil is the sigil leaf over
  `ξd = H_XI(nf_dep ‖ cm(Σ_dep) ‖ ℓ)`, with `sd` and `publisher` zero.

**Requires.** (D1) nobody can publish a signed sigil under `nf_dep`: that
takes a verification key with `H_nf(vk) = nf_dep`; (D2) a deposit list
other than consensus's gives another `cm(Σ_dep)`, hence a sigil digest in
no tree, by collision resistance. Consensus's faithfulness to L1 remains
the audit the spec describes.

---

## 7. Incoming coins

### 7.1 Received tree

`receivedCoins` is a set of coin IDs held as a gap tree (§4.3) of depth
`D_R`, grown by a proven insert in arrival order (an *indexed Merkle
tree*). Its leaf is the gap leaf `H_GAP(key ‖ next)`. No relation reads a
received coin's value or statement, so the leaf carries neither. Index 0
is the sentinel `(0^{32}, 1^{256})`; the empty set is that one leaf,
`n = 1`, whose root is the key constant `Params::recv_empty`.

**Insert `x` (non-membership and insertion in one).** With the low leaf
`(k, k⁺)` at index `j` (`gadget::insert`):

1. `k < x < k⁺` (two 256-bit comparisons): this *is* the non-membership
   proof;
2. `update(R, H_GAP(k ‖ k⁺), R₁, H_GAP(k ‖ x), j)`;
3. append `H_GAP(x ‖ k⁺)` at index `n` of `R₁`:
   `update(R₁, Z_0, R₂, ·, n)`;
4. `n < 4^{D_R}` and `n′ = n + 1 < 4^{D_R}`.

Cost: `4 D_R + 3 = 51` permutations, 512 AND rows for the comparisons.

**Requires.** (R1) non-membership; (R2) insertion on the same witness;
(R3) a canonical empty root. The spec's "using the same path that
established non-inclusion" holds for the low leaf; the append is a
second path in the same tree.

### 7.2 Alternatives

| structure | permutations per receive | notes |
| --- | --- | --- |
| SMT, 256-bit key (4-ary depth 128) | 256 | non-membership and insert share one path, computed twice |
| SMT, 128-bit key (depth 64) | 128 | truncated coin IDs |
| **indexed tree, `D_R = 12`** | **51** | + 512 AND rows; depth set by capacity, not key width |
| compressed SMT (leaves at shortest unique prefix) | — | data-dependent depth: no fixed shape |
| algebraic accumulator (batch insert, PCD-friendly) | — | below |

Tachyon's accumulator is publicly described only as supporting batch
insertion and (non-)membership proofs compatible with PCD, with history
summarised and pruned; no concrete construction is published that this
document could cost. Any algebraic accumulator (polynomial or vector
commitment) needs a large-field commitment opened in circuit, which this
binary SHA3 stack does not have cheaply. The indexed tree is the
recommendation.

---

## 8. Statements

The public state of every proof is one 32-byte digest whose kind word is
fixed by the transition that produced it
([`shielded-csv-relations.md`](shielded-csv-relations.md) §2.1):

| proof | `σ` | kind |
| --- | --- | --- |
| `A`, an account | `cm = H_ACCOUNT(keys ‖ ledger ‖ coins ‖ r)` (§5.3) | `ACCOUNT` |
| `P`, prepared | `prep = H_PREP(ξd ‖ R ‖ N)` | `PREP` |
| `P`, finalised | `fin = H_FIN(R ‖ ℓ_pub.root ‖ N ‖ ℓ_pub.N)`, a leaf of the account's history tree (§6.2) | `FIN` |

`ξd` is the sigil digest (§4.2), whose anchor is the sigil's `ℓ_t`, and
`(R, N)` the pending tree the sigil finalises (layouts:
`shielded-csv-compatibility.md` §3.7, `object::{prep, fin}`). `prep` is
the spec's PrepareSigil statement without the signature. There is no coin
statement: a coin is a `P` proof and its preimages, and the receiving `A`
step checks it ([`shielded-csv-family.md`](shielded-csv-family.md) §1.4).
The kinds `COIN_STMT` and `COIN` are retired.

### 8.1 The coin file

What a sender hands a receiver is a **coin file** (`morps_scsv::coin`,
D363): little-endian, fixed widths, no magic (it is the application's
format; the version byte is its only version).

| bytes | field |
| --- | --- |
| 1 | version, `0` |
| 1 | kind: `0` `PREP`, `1` `FIN` |
| 32 | the family key the proof runs under |
| 8 | the coin's index `i` in the batch |
| 128 | its `OUT_COIN` leaf (§6.1) |
| 256 or 128 | the statement's preimages: the `PREP` payload then its `XI` payload, or the `FIN` payload |
| 768 | its path in the batch's pending tree, `D_P = 6` levels of four digests, from the leaves up |
| 4 | the proof file's length |
| its length | `P`'s proof file (`MORPSP01`): the proof and its header, 82,146 B for an 81,672 B proof |

Beyond `P`'s proof file: **1,198 B** at `PREP` and **1,070 B** at `FIN`
(*measured* by `a_coin_file_is_its_bytes`); the worked history's coin
files are 83,328 B and 83,200 B (`tests/coin.rs`). A file is refused by name:
cut short, a version or kind not known, a payload whose kind word is not
its field's (`OUT_COIN`, `PREP`, `XI`, `FIN`), a `PREP` whose `XI` is not
the `XI` payload's digest, a proof length past the end, or bytes past the
proof. What the receiver checks before proving its Receive is
[`shielded-csv-family.md`](shielded-csv-family.md) §1.4.

---

## 9. Transitions

The transitions are split by the family's roles (§10.1,
[`shielded-csv-relations.md`](shielded-csv-relations.md) §3, which states
them as built): `A`'s six stacked at the indices of `morps_scsv::index`
(Genesis, Exclude, Send, Ratchet, Receive, ReceiveDeposit) and `P`'s one,
Prepare. This section keeps the derivation of each check; where it still
names `CoinProof`, `DepositCoin` or Exclude's finalising branch, those
checks now run inside Receive, ReceiveDeposit and Prepare. An `A` proof
has two children, a `P` proof one; a child's public state `σ_c` is a committed cell, and "open `σ_c` as `X`"
means hash a preimage with kind word `X` and equate its digest with
`σ_c`. "Open record" means hash it and equate the digest with the slot of
the opened `cm`. Fresh blinders and the new `nf_next` are unconstrained
witness. Each step below names the rule (`Cs::rule`) a refused witness
reports (`shielded-csv-implementation.md` §8).

Permutation and pool counts use the depths of §1.3; `the_budgets_hold`
asserts them.

### 9.1 Genesis

Children: none (fillers). Witness `ℓ, nf_0, nf_1, salt, r`. Rule
`genesis`.

- `ℓ.N ≥ 1`;
- `id = H_ID(ℓ.root ‖ nf_0 ‖ salt ‖ ℓ.N)`;
- keys `(id, nf_0, nf_1)`; ledger `(ledger_state = ℓ, anchor = ℓ,
  history = (Z_{D_H}, 0))`;
- coins `(received = (recv_empty, 1), pending = (Z_{D_P}, 0), balance = 0)`;
- output `cm`.

5 permutations. One function builds the records (`transition::found`),
and `DepositCoin` builds the deposit account through it (§9.6). The ID
binds the starting root and the first nullifier, so one identity has one
starting state (`shielded-csv-compatibility.md` §4.1).

### 9.2 Exclude

Moves the account's anchor forward over blocks proven free of `nf_cur`,
and in the last run before a publication outputs the prepared statement.
Child 0: an account. Witness a ledger reference `ℓ`, an order bit, a
prefix proof, `k` tiles, a finalise bit `f` and a fresh blinder. With
`a = h(anchor)`:

1. **Open** (`exclude.open`): `cm` and its three records.
2. **History** (`exclude.history`): the order bit says which of `ℓ` and
   `ledger_state` is the newer; `prefix(older, newer)`. `ℓ = ledger_state`
   passes either way.
3. **Tiles** (`exclude.tile`, `exclude.absent`): for each of the `k`
   slots, with tile height `h_j` and that block's leaf,
   `path(blockLeaf, h_j) = ℓ.root` and
   `absent(nf_cur, blockLeaf.windowRoot)` (§4.3).
4. **Coverage** (`exclude.coverage`): `a ≤ h_1 ≤ a + B`,
   `h_j ≤ h_{j+1} ≤ h_j + B`, and `h_k = h(ℓ)`. A repeated tile pads a
   slot.
5. **Seal** (`exclude.seal`): the ledger record becomes
   `(ledger_state = newer, anchor = ℓ)` with the history carried; keys and
   coins are carried as digests; `cm′` over a fresh blinder.
6. **Finalise** (`exclude.finalise`): if `f`, then `ℓ = newer`, so
   `anchor = ledger_state = ℓ`. Every run hashes
   `ξd = H_XI(nf_cur ‖ cm′ ‖ ℓ)` and lays out the prepared statement
   `(ξd, R, N)` (§8.2) from the coins record. The output is one more hash
   whose payload is `cm′`'s when `f` is clear and the statement's when it
   is set, so its digest is `cm′` or `prep`.

The output's kind makes `f` public to a consumer: `Send`, `Receive` and
`Exclude` open their child as `ACCOUNT` and take only a run with `f`
clear; `Ratchet` and `CoinProof` open `PREP` and take only a run with it
set.

Cost as built (D353, D364; §9.8) `3 + 33 + 33k + 1 = 37 + 33k`, 136 at
`k = 3`: 3 open, the new ledger record and 32 prefix, 33 a tile (a block
leaf and its `D_L` path, a gap leaf and its `D_W` path), then `cm′`.
Every run pays the prefix proof, because the shape is fixed.

**Requires** (spec's `Π_excl` and PrepareSigil). The account keeps the
invariant of §5.3 by induction from `Genesis` and `Ratchet`. Why the
anchor may move, why no `prefix(anchor, ℓ)` is needed, and why roots no
validator signed are safe to step through are argued in
`shielded-csv-compatibility.md` §§4.2 and 4.4. A dormant span of `T`
blocks takes `⌈T / B⌉` tiles, `⌈T / (kB)⌉` transitions. Straight after
`Ratchet` the anchor is the ledger state, and a finalising run with
`ℓ = anchor` and `k` tiles at `h(anchor)` passes, so the spec's `m ≥ 1`
holds in every case.

### 9.3 Send

Child 0: an account. Open `cm` and coins; keys and ledger are carried as
digests. Witness 16 outgoing-coin leaves `(tag_j, recipient_j, value_j)`,
the batch's path above its subtree and a fresh blinder.

- **Align** (`send.align`): `N` is a multiple of 16, its low four bits
  zero;
- **Amounts and balance** (`send.amount`, `send.balance`): each
  `value_j ≤ MAX_MONEY`, and the running balance
  `b_{j+1} = b_j − value_j` has no borrow, from `b_0 = balance` to
  `balance′ = b_16`, each `b_j` committed;
- **Append** (`send.append`): the 16 leaves hash into a subtree of height
  2 (five nodes), which replaces `Z_2` at subtree index `N / 16` of the
  pending tree by an update over the `D_P − 2 = 4` levels above it
  (§1.5); `N′ = N + 16 ≤ 4^{D_P}`;
- **Seal** (`send.seal`): coins `(received carried, pending = (R′, N′),
  balance′)`; output `cm′`.

33 permutations: 2 open, 16 leaves, 5 subtree nodes, 8 update, 2 new. In
general `4 + 16 + 5 + 2(D_P − 2)`. Every `tag_j` is free (§6.3), and an
unused slot holds a filler (§6.1). A payment of more than 16 coins is
more than one `Send`. `Send` touches no key, no ledger field and no
history.

### 9.4 Ratchet

Child 0: a prepared statement (§8.2). Witness the statement and its sigil
digest, the publication and its prefix proof, the account `σ′` the sigil
commits to, the history tree's path at its first free index, the new
`nf_next` and a fresh blinder.

1. **Open** (`ratchet.open`): open `σ_0` as `PREP` and its `ξd` as `XI`.
2. **Publication** (`ratchet.publication`): §4.5 on `ξd` with its anchor
   `ℓ_t`, which gives `ℓ_pub`.
3. **State** (`ratchet.state`): open `σ′` under `ξd.cm`, and its three
   records; `ξd.nf = nf_cur`.
4. **History** (`ratchet.history`): append
   `H_FIN(R ‖ ℓ_pub.root ‖ N ‖ ℓ_pub.N)` at index `F < 4^{D_H}` by an update
   from `Z_0`, with `(R, N)` the pending tree of `σ′`; `F′ = F + 1`.
5. **Advance** (`ratchet.seal`): keys `(id, nf_next, fresh)`; ledger
   `(ledger_state = anchor = ℓ_pub, history′)`; coins with the received
   set and balance carried and the pending tree reset to `(Z_{D_P}, 0)`;
   output `cm`.

93 permutations: 2 open the statement, 58 publication, 4 open `σ′`,
1 finalisation leaf, 24 history update, 4 new. `ℓ_pub` is determined:
§4.5 makes the sigil's block the newest under it.

**Soundness (sketch).** Step 2 places the sigil over `σ′` in a block
within `B` after its anchor and on the anchor's chain, step 3 ties it to
the key `σ′` holds, and the finalising `Exclude` proved that key
unpublished through the anchor; so it is the first publication of
`nf_cur` after the account's last finalisation. The spec's `π_hist`
(`σ′.ledger_state ≼ ℓ_pub`) is step 3 of §4.5, because `σ′.ledger_state`
is `ℓ_t`. The rest is the spec's `applySigil`.

### 9.5 CoinProof

Child 0: a prepared statement (§8.2). It needs no opening of the sender's
account, so the payee runs it. Witness the statement and its sigil digest,
the publication and its prefix proof, and the coin leaf with its index `i`
and path.

1. **Open** (`coin.open`): open `σ_0` as `PREP` and its `ξd` as `XI`.
2. **Publication** (`coin.publication`): §4.5, which gives `ℓ_pub`.
3. **Membership** (`coin.membership`): `path(outLeaf, i) = R` and `i < N`,
   with `(R, N)` the statement's; `coinID = H_SEND(tag)`.
4. Output `stmt` (§8.1), with anchor `ℓ_pub`.

70 permutations: 2 open, 58 publication, 1 + `D_P` = 7 for the coin and
its path, 3 for the ID, the body and the statement. `CoinProof` and
`Ratchet` take the same child and do not depend on each other.

### 9.6 DepositCoin

Children: none (fillers). Witness `ℓ`, the deposit coins' pending tree
`(R, N)`, the publication of the deposit sigil, and the coin leaf with
its index `i` and path.

1. **Account** (`deposit.account`): `nf_dep = H_DEP_NF(ℓ)`, and
   `cm(Σ_dep)` through Genesis's builder (§6.4), which also checks
   `ℓ.N ≥ 1`.
2. **Publication** (`deposit.publication`):
   `ξd = H_XI(nf_dep ‖ cm(Σ_dep) ‖ ℓ)`, then steps 1 and 2 of §4.5, which
   give `ℓ_pub`. Step 3 does not run: consensus builds the deposit sigil
   itself, so its leaf in a block fixes `ℓ`, and there is no window to
   check.
3. **Coin** (`deposit.coin`): `path(outLeaf, i) = R`, `i < N`, and
   `coinID = H_DEP(tag)`.
4. Output `stmt` (§8.1), with anchor `ℓ_pub`.

43 permutations: 1 nullifier, 5 account, 1 sigil digest, 26 publication,
10 coin. A deposit statement has the form of a sent coin's, so `Receive`
needs no change.

### 9.7 Receive

Child 0: the recipient's account. Child 1: a coin proof. Witness the coin
statement and body, the address blinder, the insertion, an order bit, a
prefix proof and a fresh blinder.

- **Open** (`receive.open`, `receive.coin`): `cm` and its three records;
  open `σ_1` as `COIN_STMT` and its body as `COIN`;
- **Address** (`receive.address`): `body.recipient = H_ADDRESS(id ‖ r)`;
- **Replay** (`receive.replay`): insert `body.coinID` into the received
  set (§7.1);
- **History** (`receive.history`): the order bit says which of
  `ledger_state` and the coin's anchor is the newer; `prefix(older,
  newer)`, and `ledger_state := newer`. Equal roots pass either way, and
  the coin's anchor is always in the output's history;
- **Amount** (`receive.amount`): `balance′ = balance + value ≤ MAX_MONEY`;
- **Seal** (`receive.seal`): the anchor, the history and the pending tree
  carry over; output `cm′`.

93 permutations: 4 open, 2 statement and body, 1 address, 51 insert, 32
history, 3 new. A receive that moves `ledger_state` past the anchor means
the next finalising `Exclude` must reach the new `ledger_state`.

### 9.8 Summary

As built (D353, D364, *measured* by `the_budgets_hold`;
[`shielded-csv-relations.md`](shielded-csv-relations.md) §4):

| role | transition | children read | permutations | pool slots | dominant cost |
| --- | --- | --- | --- | --- | --- |
| `A` | Genesis | 0 | 5 | 2 | |
| `A` | Exclude (`k = 3` tiles) | 1, an account | 136 | 3 | prefix; ledger path + gap path per tile |
| `A` | Send (16 coins) | 1, an account | 33 | 3 | hashing the batch, the pending update |
| `A` | Ratchet | 1, a `PREP` in slot 1 | 93 | 1 | publication, history append |
| `A` | Receive, both kinds | 2, an account and a `P` | 159 | 3 | publication, insert, prefix |
| `A` | ReceiveDeposit | 1, an account | 132 | 2 | publication, insert, prefix |
| `P` | Prepare, both kinds | 1, an account | 18 | 1 | history path at `f` |

Every one is single-block hashes of its role's one `APP` class: `A`'s of
256, whose six transitions fill six of eight stacked slots and the
selector's header the last; `P`'s of 32, one transition and no header.

--- | --- | --- | --- | --- |
| Genesis | 0 | 5 | 2 | |
| Exclude (`k = 3` tiles) | 1, an account | 40 + 28k = 124 | 3 | prefix; ledger path + gap path per tile |
| Send (16 coins) | 1, an account | 33 | 3 | hashing the batch, the pending update |
| Ratchet | 1, a `PREP` | 93 | 1 | publication, history append |
| CoinProof | 1, a `PREP` | 70 | 1 | publication |
| DepositCoin | 0 | 43 | 2 | publication |
| Receive | 2, an account and a coin | 93 | 1 | insert, prefix |

Every one is single-block hashes of the one `APP` class. The largest,
`Exclude`, fills a class of 128 with its 124 hashes, 3 pool slots and the
selector's slot. The seven transitions fill seven of eight stacked slots,
and the selector's header the last.

---

## 10. What this needs from the proof system

### 10.1 Two roles of one family

The relations are proved on the family `{A, P}`
([`shielded-csv-family.md`](shielded-csv-family.md), built in step S2,
D355): `A` is clear, of arity 2 over the groups `(A, 1)` then `(P, 1)`, and
carries the six account transitions; `P` is padded, of arity 1 over
`(A, 1)`, and carries Prepare. Roles keep an `A` out of `P`'s slot and a
`P` out of `A`'s first; the kind words keep `prep` and `fin` apart within
`P`'s slot. `Receive` needs two real children of unrelated depths; a
transition that reads one slot sets the other to its group's dummy, whose
state is zero and cannot be opened (`business-logic.md` §2.3), and no depth
is public. Only `P` is sent, so only `P` is zero knowledge.

### 10.2 Hashes

One class a role, `HashClass { hashes, payload_len: 128, tag: 0x14, salt:
Unsalted }` with 256 hashes in `A` and 32 in `P` (`ACCOUNT_CLASS`,
`PREPARE_CLASS`), placed in a free aligned gap of group 0's instance axis
(`business-logic.md` §5.2, [`shielded-csv-family.md`](shielded-csv-family.md)
§2.2). The tiles are `App.Preimages` (lanes 0–15),
`App.Digests` (lanes 0–3) and `App.ChildState`.

### 10.3 Rows

- Boolean-scaled packed rows (§1.5) are `Transition::when_equal`.
- Comparisons, adds and subtracts are one AND row a bit; no multiplications
  anywhere.

### 10.4 Trust boundary

No signature is verified in circuit. Every ledger root a proof touches is
the account's own (`ledger_state`, `anchor`), a root `ℓ` an `Exclude`
moves to, `ℓ_pub`, or a tile's, each pinned to another by prefix and path
proofs. The roots an `Exclude` steps through are signed by no validator;
each is a prefix of the next and the last is a sigil's anchor, which
consensus checks (`shielded-csv-compatibility.md` §4.2). A proof is
therefore sound *relative to* the ledger root its consumer authenticates:
a recipient whose `ledger_state` is authenticated (signed, or a prefix
of signed) receives only coins whose anchors are prefixes of it, and every
root behind those anchors (exclusion tiles, publication) is then authentic
by §3.4's transitivity. `B` is a public input, the family's one network
parameter (D371, [`network-parameters.md`](https://github.com/idealgroup/MORPS/blob/main/docs/network-parameters.md) §4.4):
every proof in a tree runs under the root's `B`, and a verifier decides
only proofs of its own network.

### 10.5 Public state

The spec's account proof exposes `ledgerState` (the implementation's stub
exposes `anchor`, the sent-coins root and `finalisedIndex`). Here the
account proof exposes `cm` only; a field is exposed by a proof that
outputs it, as `P` outputs the sigil digest and the pending tree (`prep`)
or a finalisation leaf with its publication root (`fin`). Nothing in the
protocol needs more.

---

## 11. Where this departs from the spec

1. **Hash function.** The spec says "a domain-separated hash"; the
   implementation's `crates/core/src/hash.rs` is MORPS's *retired*
   overwrite-mode duplex (no padding, length-prefixed leaves) and claims
   it is what MORPS proves. MORPS hashes with FIPS-202 SHA3 in the
   fresh-sponge format of `hash-function.md` §4.1. Every hash a proof
   opens is that format under tag `0x14` (§1.2), so consensus and wallet
   must compute those with it (`morps_hash::Framed`, its Python twin
   `python/morpsa/sponge.py`'s `framed`, or any SHA3-256). Hashes no proof
   opens keep `hash_bytes` (`shielded-csv-compatibility.md` §1.2).
2. **Ledger accumulator.** MMR → fixed-depth 4-ary tree with an explicit
   length (§3.2): one proof shape. The leaf gains a fixed layout (§3.1)
   and the "ledger root" is `H_LEDGER(root ‖ N)`.
3. **Window set.** SMT keyed by 32-byte public keys → gap tree keyed
   by the 32-byte `nf`, built in arrival order (§4.3), about eight times
   fewer permutations per tile.
4. **`finalisedIndex` removed.** Outgoing coins are a pending tree and a
   history tree of finalisations (§6); "finalised" is structural.
5. **Coin anchor.** The spec's coin anchor is the sender's *current*
   account anchor, so it can differ between two proofs of one coin. Here
   it is the publication root of the sigil that finalised the coin, which
   the publication check fixes (§4.5), so a coin has exactly one
   statement.
6. **Coin ID, as the spec.** `coinID = H_SEND(tag)` or `H_DEP(tag)`,
   derived in the coin proof from a free tag (§6.3). Raised only: the
   invoice format has no field to carry a recipient-chosen tag.
7. **Exclusion lives in the account chain.** The spec's `Π_excl` is a
   list of snapshots checked by PrepareSigil; a list has no fixed shape.
   Here it is folded tile by tile into the account's anchor by `Exclude`
   (§9.2), using only Merkle paths the vRPC serves, and the last run is
   the spec's PrepareSigil. Consequences: `anchor` is the root through
   which `nf_cur` is proven unpublished (§5.3), not the last publication
   root; the tiles are part of `Σ`, so exclusion is done before signing,
   as the spec's payment flow orders it; a publication delayed past the
   `B`-block bound needs another finalising `Exclude` and a re-sign under
   the spec's retry rules. `consensus.md`'s plan of a fixed-size proof
   produced by the archive is the alternative (§12, question 1).
8. **Nullifier.** Proofs see `nf = H_nf(vk)`, a 32-byte digest consensus
   computes; the signature scheme is a black box to every relation
   (§4.1). With BIP340 and `H_nf = key_of` the sigil's wire format is
   unchanged.
9. **Sigil leaf.** Spec and implementation hash
   `nullifier ‖ cm ‖ sig ‖ publisher` flat. Here the leaf is
   `(ξd, sd, publisher)` in accepted order, the anchor is inside `ξd` so
   that the finalising `Exclude` sets it in circuit, and a proof names a
   sigil by `ξd`, not by its signature (§4.2).
10. **`MAX_MONEY`, as the spec.** `21·10^14`, checked as 51 bits and one
    comparison with the constant (§1.1).
11. **Account-proof public inputs.** `cm` only (§10.5).
12. **Ledger references in proven objects.** `anchor`, `ledgerState`, a
    sigil digest's anchor and a coin's anchor are stored as `(N, root)`,
    not as digests, so `h(ℓ)` is a field and no transition hashes a ledger
    digest (§3.3).
13. **Capacities.** Every tree has a fixed depth. Consensus must cap
    sigils per block (2^16), nullifiers per window (2^20 − 1) and deposit
    coins per block (4,096). An account caps coins between finalisations
    (4,096: more needs a finalisation first), finalisations (2^24) and
    received coins (2^24 − 1); past the last two it migrates to a new
    account (spec's "future work").
14. **Coin-anchor privacy (raised, not changed).** The anchor names the
    sender's publication block, so the recipient learns the sender
    published in that block, among its few sigils. A `CoinProof` could
    instead output any ledger root extending the publication root (one
    more `prefix`, +32 permutations), letting the prover cite the tip.
    Recommended, but it reverts item 5's "one statement per coin": replay
    protection already keys on `coinID` alone, so the cost is only that
    one coin has more than one statement.
15. **No standalone ledger update.** The spec's "Update ledger state"
    relation is folded into `Exclude` (§9.2). No transition needs a ledger
    move of its own: `Exclude`, `Receive` and `Ratchet` each move
    `ledger_state`, as the spec's `updateLedgerState` calls have them.
16. **Send in batches.** The spec's `Send` appends one coin at a time.
    Here a `Send` appends an aligned batch of 16 (§9.3), any number of
    times before a finalisation, and fills out with zero-value coins. A
    payment of more than 16 coins is more than one `Send`.
17. **No hash-to-curve in a proof.** The spec's deposit key `P_dep(ℓ)` is
    computed inside the coin proof. Under the hash rule that is impossible;
    `nf_dep = H_DEP_NF(ℓ)`, a SHA3 hash, replaces it (§6.4).
18. **Deposit account, as the spec.** The spec recomputes `Σ_dep`, with an
    MMR over a private list of outputs. Here `DepositCoin` rebuilds
    `Σ_dep` through Genesis's builder, its outputs a fixed-depth pending
    tree, and opens one coin under it (§9.6).
19. **Coin ID domains, as the spec.** `H_SEND` and `H_DEP` are two kinds
    of the one hash (§6.3).

## 12. Open questions

1. **Exclusion as account transitions or as a separate statement?** A
   separate exclusion statement (`nf`, a range, `L`) built by anyone — the
   vRPC, or an archive folding its own tiles — and consumed by the
   finalising `Exclude` would let exclusion be outsourced, at the price
   of revealing `nf` to its prover (the vRPC already learns it by serving
   the tiles), a statement kind of its own and the spare eighth slot.
2. **Depths** (§1.3): the six values are placeholders.
3. **Re-anchoring** (§11, item 14).
4. **Window length `B`**: is a ledger with `B = 1` ever wanted? Per-block
   exclusion would then need a sigil tree sorted by `nf` (§4.4).
5. **The tag byte.** `0x14` for every application, or one tag per
   application? One per application costs nothing extra for a proof
   that runs one application, and separates applications' digests as
   functions; kinds already separate this application's objects.
