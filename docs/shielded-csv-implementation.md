# Shielded CSV: implementing the relations

> **Before the MAC change.** This document describes the relations before
> MAC-authenticated sigils. The account's layout, the seventh transition
> (Disprove), the `next` check and the published leaf are in
> [`shielded-csv-sigil-mac.md`](shielded-csv-sigil-mac.md), which is the
> current design where the two differ.

**Status:** implemented in `morps-scsv` (D225, D226), with the recommended decisions of
§10. Built on the application layer (`docs/business-logic.md`,
`morps::app`, `docs/public-api.md` §2.2). The objects and transitions are specified in
[`shielded-csv.md`](shielded-csv.md), with the layouts and the side taken
for each mismatch in
[`shielded-csv-compatibility.md`](shielded-csv-compatibility.md); this
document says how to build them and which parts of the protocol had to
change so that every proven hash is one MORPS proves. Source spec:
`idealgroup/shielded_csv` at `ad8fc94` (2026-11-09), and the repository at
`32c55b9` for the compatibility design. Hash and pool counts are asserted
by tests (§8); row counts marked *est.* are worked by hand.

---

## 1. The hash rule

**Exactly one hash is arithmetized:**

$$ \mathsf{H}(m) = \mathrm{SHA3\text{-}256}(m \,\Vert\, \mathtt{0x14}), \qquad |m| = 128 \text{ bytes} . $$

It is MORPS's fresh-sponge format with tag `0x14` (`hash-function.md`
§4.1, `morps_hash::domain::APPLICATION`): one permutation, payload in lanes
0–15, tag and padding in lane 16, zero capacity. It is ordinary FIPS-202
SHA3-256 of a 129-byte string, so consensus and wallets can compute it with
any SHA3 library; checked with Python's `hashlib` against
`morpsa.sponge.framed`. For `m = 0^128` the digest is
`7503f2cfe87870f46d636bdbb72f31590e32aa8ac8d570afc076169b99e92dfa`, which
becomes a known-answer test.

Why only this one: the application layer proves a single class,
`{ n, 128, 0x14, Unsalted }`. Another payload length or tag is another
class, window and tile set. So:

- the only hashing call in a relation is `Preimage::finish` (§3);
  there is no compression function, no second length and no other tag;
- a relation reads a digest only as the first 32 bytes of the output;
- every relation is fixed-shape: no hash count depends on a witness.

A hash may be computed **outside** a proof in any format, but anything a
proof later opens must be this format. Hashes that stay outside are listed
in §2.2.

---

## 2. Audit of the spec's hashes

### 2.1 What cannot be proven as the spec has it

| # | spec | why it does not fit | resolution |
| --- | --- | --- | --- |
| 1 | `crates/core/src/hash.rs`: overwrite duplex, `0x10 ‖ len ‖ data` and `0x11 ‖ l ‖ r`, no padding. The module and `protocol.md` say this is what MORPS proves. | MORPS retired that sponge. It proves FIPS-202 SHA3 in the framed format now. | Every commitment moves to `H`. A consensus-format change on the `shielded_csv` side. |
| 2 | **`P_dep(ℓ)`: a hash-to-curve "computed by consensus and inside the coin proof alike".** | Not a SHA3 hash, plus curve arithmetic. Nothing in MORPS proves it, and it must not be arithmetized. | **Needs agreement.** Replace the point by `nf_dep(ℓ) = H_DEP_NF(ℓ)`, one hash of the proven format (§6). |
| 3 | Sigil leaf `H(nullifier ‖ cm ‖ sig ‖ publisher)`, 160 bytes. | Over 128 bytes, so two blocks: a different class. | `shielded-csv.md` §4.2: a 128-byte leaf over the sigil digest `ξd`, a digest `sd` of the key and signature that no proof constrains, and the publisher. |
| 4 | Node `hash_pair`, 64-byte payload. | Tag `0x11`, 64 bytes: a second class. | 4-ary nodes, exactly 128 bytes. |
| 5 | History MMR. | Peak count is the popcount of `N`: data-dependent hashing. | Fixed-depth 4-ary tree with explicit `N` (`shielded-csv.md` §3). |
| 6 | Window SMT keyed by 32-byte nullifier (`sparse_merkle_tree`). | Fixed shape, but depth 256 per non-membership. | Sorted gap tree over the 32-byte `nf` (`shielded-csv.md` §4.3). |
| 7 | Sigil tree, `merkle_cbt` complete binary tree. | Binary nodes; shape depends on the count. | 4-ary fixed-depth tree in accepted order (`shielded-csv.md` §4.2). |
| 8 | Deposit case: "compute `Σ_dep` from `ℓ` and the deposit outputs", with the outputs a private list and `sentCoins` an MMR. | Unbounded hashing in one relation. | `Σ_dep` rebuilt with the deposit coins as a fixed-depth pending tree; the proof opens one path (§6). |
| 9 | Variable-width `hash_bytes` preimages for IDs, addresses, commitments. | Only 128-byte payloads. | Every object has a fixed 128-byte layout (`shielded-csv.md` §§3–8). A value over 128 bytes is a tree or a digest. |

### 2.2 What stays outside the proofs

Never arithmetized; a proof sees at most an opaque value.

| hash | where | what reaches a proof |
| --- | --- | --- |
| BIP340 tagged SHA-256 | sigil and validator signatures, verified by consensus and wallets | nothing |
| SHA-256d | Bitcoin txids and block hashes | nothing directly; the deposit tag below |
| `nf = H_nf(vk)` (`key_of` under BIP340) | consensus and wallet | the 32-byte `nf` |
| `sd = hash_bytes(vk ‖ sig)` | consensus | the 32-byte `sd`, never constrained |
| a deposit coin's tag | consensus | the 32-byte tag, hashed under `H_DEP` in the proof |
| `hash_bytes`: seed derivations, signing messages, ids (`shielded-csv-compatibility.md` §1.2) | wallet, consensus | nothing |
| deposit address in `OP_RETURN` | L1 | the 32-byte `recipient`, already an `H_ADDRESS` digest |
| faucet SHA-256 (`wallet.md`), key derivation | wallet | nothing |

### 2.3 Coin ID

The spec derives `coinID = H_send(coinTag)` or `H_dep(coinTag)` inside the
coin proof, so that nobody can send a coin carrying a pending deposit's ID
and make the deposit unreceivable. Both are provable hashes, and the
relations use them: `H_SEND` (`0x11`) and `H_DEP` (`0x12`) are two kinds of
`H` over the 32-byte tag, one permutation in `Receive` and in
`ReceiveDeposit` (`shielded-csv.md` §6.3). The tag itself is free.

---

## 3. One definition per relation

The application layer separates rows (`Builder`, `Transition`) from witness
(`Step`). Writing
each relation twice would let the two drift, so a relation is one generic
function run under the two backends of `morps::app`
(`business-logic.md` §6.3):

- `Shape` emits rows into an application's `Transition`. It holds no values, so a
  relation cannot branch on a witness and its shape is fixed by type.
- `Fill` computes the payloads of a `Step` from a plain witness, and reports
  a constraint that fails on it as a typed refusal, before any proving.

```rust
pub trait Cs: Sized {
    type Bit: Clone;   // Lin under Shape, bool under Fill
    type Witness;      // only Fill reads it
    type Done;         // Usage under Shape, Result<Filled, Refused> under Fill

    fn mul(&mut self, a: &Self::Bit, b: &Self::Bit, x: &Self::Bit) -> Self::Bit; // new c: a·b = c + x
    fn commit(&mut self, a: &Self::Bit) -> Self::Bit;                            // new bit equal to a
    fn zero(&mut self, a: &Self::Bit);                                           // packs 128 to a row
    fn when_equal(&mut self, s: &Self::Bit, a: &[Self::Bit], b: &[Self::Bit]);
    fn mux(&mut self, s: &Self::Bit, a: &[Self::Bit], b: &[Self::Bit]) -> Vec<Self::Bit>;
    fn free(&mut self, n: usize, f: impl FnOnce(&Self::Witness) -> Vec<bool>) -> Vec<Self::Bit>;
    fn child_is(&mut self, child: u32, opened: &Out<Self::Bit>);                 // σ_c = this digest
    fn output(self, state: &Out<Self::Bit>) -> Self::Done;                       // σ = this digest
    // and lit, xor, rule, and the slot operations Preimage calls
}

impl Preimage {
    pub fn record<C: Cs>(cs: &mut C, label: u8) -> Self;  // pins unnamed bytes to zero
    pub fn node<C: Cs>(cs: &mut C) -> Self;               // every byte named: four digests
    pub fn set<C: Cs>(&mut self, cs: &mut C, f: Field, v: &[C::Bit]);   // assign, and constrain equal
    pub fn set_when<C: Cs>(&mut self, cs: &mut C, s: &C::Bit, f: Field, v: &[C::Bit]);
    pub fn input<C: Cs>(&mut self, cs: &mut C, f: Field, v: impl FnOnce(&C::Witness) -> Vec<u8>) -> Vec<C::Bit>;
    pub fn read<C: Cs>(&self, cs: &C, f: Field) -> Vec<C::Bit>;
    pub fn finish<C: Cs>(&mut self, cs: &mut C) -> Out<C::Bit>;         // pins zero fill
}
```

The types carry the rules the application layer leaves to the author:

- `output` takes an `Out`, the digest of a hash, and returns the only value
  of a transition's return type. A relation that never binds its state does
  not compile.
- `child_is` takes an `Out`, so a child's state can only be read as a hash
  output. A dummy child, whose state is zero, can never be opened
  (`business-logic.md` §2.3).
- `Preimage` is the only way to hash, which enforces §1.
- `object::kinded` is a record labelled by its kind, with its kind word set.
- `Filled::last` holds each kind's last payload, so a wallet takes its next
  records from the run itself and has no second copy of the transition.
- `Field` is a named byte range from the layout table of each object, so a
  relation names `coins::BALANCE`, not an offset.

**Storage.** Hash slots are allocated from 0 upward. Bits that are not part
of any preimage (carries, digit ANDs, indices) come from a pool allocated
down from slot 126, 1,024 bits per slot. Slot 127 holds the selector
(`Builder::selector_hash`). The two ends must not meet; the builder asserts
it. Both backends allocate in the same order because they run the same code.

**Fan-in.** A `Lin` carried across many additions grows: a running balance
written as forms is quadratic in entries. Any value used across more than one
step is committed to the pool (see `Send`, §5).

---

## 4. Gadgets

The tree gadgets are in `morps-scsv`'s `gadget.rs`. The word gadgets (`add`,
`sub`, `lt`, `le`, equality, constants) are `morps::app`'s,
shared with every application. All of them sit on `Cs`.

| gadget | pool bits | AND rows | packed rows | notes |
| --- | --- | --- | --- | --- |
| `digit(b0, b1) → e[4]` | 1 | 1 | 0 | `e3 = b0·b1`; others are linear |
| `add(a, b)`, `sub(a, b)` | w | w | 0 | ripple carry; the last carry asserted |
| `lt(a, b)` for 64, 128, 256 bits | w | w | 0 | `a + ¬b + 1` does not carry out; `le` is `sub` the other way, its difference unused |
| `mux(s, a, b)` | w | 0 | 4 per 256 | a fresh output and two guarded equalities |
| `path(leaf, index) → root` | 1 per level | 1 per level | 8 per level | |
| `update(root, leaf, root', leaf', index)` | 1 per level | 1 per level | 24 per level | shared digits, equal siblings |
| `prefix(L1, L2)` | 1 per level + 64 | 1 per level + 64 | 28 per level | `shielded-csv.md` §3.4 |
| `newest(L, leaf)` | 64 + 1 per level | 64 + 1 per level | 8 per level | decrement of `N` |
| `money(v)` | 51 | 51 | 13 bits of one | high bits zero, then `le` against `MAX_MONEY` |
| `absent(x, root)` | 512 + index + 1 per level | 512 + 1 per level | 8 per level | two 256-bit `lt` on one gap leaf |
| `insert(key, root, n)` | 512 + 2 per level | 512 + 2 per level | 24 × 2 per level | the same gap leaf, then two updates |
| `carry(new, old, fields)` | 0 | 0 | 2 per 256 bits | a record field copied by equality |
| `published(ξd)` | the rows above | | | a sigil leaf and its path, then `newest` (`shielded-csv.md` §4.5, steps 1–2) |
| `publication(ξd, ℓ_t)` | the rows above | | | `published`, `prefix`, and the window bound (§4.5) |

**Key order is normative.** A 32-byte key compared by `lt` (a nullifier or
a coin ID) is in byte-lexicographic order, byte 0 most significant
(`gadget::lex` reverses the bytes of its little-endian bits), and consensus
sorts `[u8; 32]` by the same order (`shielded-csv-compatibility.md` §2,
row 18).

---

## 5. Budgets

The relations are split by role
([`shielded-csv-relations.md`](shielded-csv-relations.md) §4): `A`'s class
holds 256 hashes (`ACCOUNT_CLASS`, slot 255 the selector), `P`'s 32
(`PREPARE_CLASS`, slot 31). `the_budgets_hold` asserts every column below,
and that a step's hashes and pool slots leave the selector's slot free.

| role | transition | children read | hashes | pool slots | rows | entries |
| --- | --- | --- | --- | --- | --- | --- |
| `A` | Genesis | 0 | 5 | 2 | 106 | 8,633 |
| `A` | Exclude, `k = 3` | 1 | 136 | 3 | 3,670 | 323,775 |
| `A` | Send, 16 coins | 1 | 33 | 3 | 1,993 | 62,202 |
| `A` | Ratchet | 1 (slot 1) | 93 | 1 | 1,445 | 243,550 |
| `A` | Receive, both kinds | 2 | 159 | 3 | 3,045 | 446,728 |
| `A` | ReceiveDeposit | 1 | 132 | 2 | 2,425 | 350,947 |
| `P` | Prepare, both kinds | 1 | 18 | 1 | 276 | 33,424 |

`A`'s six transitions fill six of eight stacked slots; the seventh holds
one unsatisfiable row and the eighth the selector's header (10 rows,
`Builder::build`, `business-logic.md` §4.3), whose rows are the first of
every slot's row indices, so a transition's rows start past them.
`Exclude` is the largest block, so `lg_rows = 12`, `lg_t = 3`. `P` has one
transition, no header: `lg_rows = 9`, `lg_t = 0`. All asserted.
`A`'s rows hold 1,435,881 entries in bit form, `P`'s 33,424. Exclude's
three window paths are `D_W = 15` levels each, the wallet's (D364).

`Send` commits each running balance: for each of the 16 slots, 51 bits of
the range check against `MAX_MONEY`, 51 borrow bits and 51 balance bits.

**Measured** on the family `{A, P}` (D355,
[`shielded-csv-family.md`](shielded-csv-family.md) §8), the real rows and
the real witnesses of the worked history (`tests/end_to_end.rs`), against
the family without applications, at rate 1/64:

| | `A` without | `A` | `P` without | `P` |
| --- | --- | --- | --- | --- |
| Own-verifier `Aux` as a child | 6,838 | 7,094 | 5,806 | 6,088 |
| Transcript (FS) blocks | 1,169 | 1,173 | 992 | 999 |
| Proof bytes | 94,328 | 95,704 | 80,920 | 81,672 |
| Verifier multiplications | 9,137 | 9,613 | 7,734 | 8,177 |
| Permutations to verify | 1,603 | 1,607 | 1,426 | 1,433 |
| `D`, bits | 2,430,336 | 2,703,488 | 1,297,664 | 1,335,680 |
| Accumulator | (6, 10) | (6, 10) | (5, 11) | (5, 11) |

Every proof of a role, whichever transition, has its role's figures,
except that a proof whose query positions collide is smaller (held, since
D361, on the synthetic family of this shape, whose figures are these).
Proving `bob.receive` (`A`) took
253–265 ms of single-thread CPU and `alice.prepare` (`P`) 147–157 ms, at
a load of about 55 (`check-release`, the memory test of before D361).

**The matrix.** An application's rows are never dense. Their linear
constraints are packed aligned, each at the slot of its bit
(`business-logic.md` §6.1, D246), so most of the entries are whole
elements, each held as one field-form entry of `R` (D234); the rest are
stored sparse in bit form (`Views::raw`). A tree level is about 2,070 entries: the current digest goes to one of four
child slots by a conditional equality per slot, eight packed rows of 128 slot
bits, 128 digest bits and the digit's form. An `update` level is three times
that and a `prefix` level about 6,300, so the trees are almost all of it.
Equality of 256 bits is 514 entries, a 64-bit `add` 383, before the whole
elements fold. The SC consumer's CART file, the child verifier's `V` and
`R` with the application's rows, is 2,285,744 bytes for `A` (stacked over
its two groups) and 915,472 bytes for `P`'s one group (D355); the seven
transitions' one-group file was 1,769,664 bytes.

---

## 6. Deposits

The spec's deposit account needs a curve point in the proof. The
replacement keeps the spec's account and guarantees with SHA3 only
(`shielded-csv.md` §6.4, §9.6; `shielded-csv-compatibility.md` §4.8):

- **`nf_dep(ℓ) = H_DEP_NF(ℓ.root ‖ ℓ.N)`**, the whole digest, names the
  deposit sigil. A signed sigil could only claim this `nf` with a
  verification key whose `H_nf` lands on it, so nobody can publish under
  it, which is what the nothing-up-my-sleeve point gave.
- **`Σ_dep`** is built by the function `Genesis` uses (`transition::found`)
  at `ℓ`, with `nf_dep` as its first nullifier, the salt, `nf_next` and
  the blinder zero, and the block's deposit coins as its pending tree
  `(R, N)` of depth `D_P`, using the ordinary outgoing-coin leaf.
- **`ReceiveDeposit`** reads no child for the deposit. It rebuilds
  `cm(Σ_dep)`, forms `ξd = H_XI(nf_dep ‖ cm(Σ_dep) ‖ ℓ)`, opens the sigil
  under a block's `sigilRoot` and the block as newest under `ℓ_pub`
  (`gadget::published`, without the window check), opens one coin at
  `i < N` under `R`, and credits it to the account of child 0 under the
  coin ID `H_DEP(tag)`, as `Receive` credits a sent coin
  ([`shielded-csv-relations.md`](shielded-csv-relations.md) §3.6).

---

## 7. Code layout

The crate `morps-scsv` depends on `morps` alone (its tests still on the
internal crates, `docs/public-api.md` §3.3). The proof-system
crates do not depend on it.

```text
morps-scsv/src/
  lib.rs         depths, Params, account_rows() and prepare_rows() -> Rows,
                 the two classes, one *_step per transition
  hash.rs        H and node
  object.rs      named fields of every object, kinded, Payload, Account
  gadget.rs      digit, path, update, prefix, newest, money, absent, insert,
                 carry, published, publication
  transition.rs  A's genesis, exclude, send, ratchet, receive, receive_deposit;
                 P's prepare; their witnesses, credit and the filler
  tree.rs        Tree (the ledger, pending, history and sigil trees), GapTree
                 (the window and the received set), their paths
  testing.rs     a worked history and its witnesses (behind the `testing` feature)
morps-scsv/tests/
  history.rs     the library's family {A, P} keygen'd, its key directory kept
                 under the target directory, the worked history proved over files
  end_to_end.rs  every relation through the family keygen and a proof (slow tier)
```

The tests name no MORPS crate but `morps` (`docs/public-api.md` §6.5).

The constraint system and the word gadgets are `morps::app`'s, the row
evaluator `morps::testing::holds`.

`tree.rs` is the native counterpart a wallet and the tests need. Consensus
integration is in the `shielded_csv` repository and out of scope here.

The AGENTS rules apply as they do to any application: rows and witness come
from one definition, there is no mode flag (the backend is a type), and a
refused witness is a typed error. A relation contains no zero-knowledge code;
the blinders in payloads are protocol data, not proof-system pads.

---

## 8. Evidence

In `src/tests.rs`, on the fifteen-step worked history of `testing::history`
that uses every transition (`shielded-csv-compatibility.md` §6): two
deposits and their receipts, a send, an exclusion, two finalisations with
their ratchets, a coin proof before the first ratchet, and a second
account's genesis, receipt and exclusion to an older ledger:

- **Hash conformance.** Every payload of every step against an independent
  `SHA3-256(payload ‖ 0x14)`, and §1's known answer.
- **Rows and witness agree.** Every honest step satisfies its rows, evaluated
  directly from the emitted `Rows` (`morps::testing::holds`).
- **A moved bit breaks the rows.** A sample of payload and pool bits of each
  step, and the output and child states; the header's slot holds of no step.
- **Budgets.** Each transition's hash and pool counts against §5, and the
  shape of the key.
- **Refusals.** A named rule (`Cs::rule`, `shielded-csv.md` §9) for each way
  a witness can be false, such as tiles out of order or past the window, a
  finalising run to an older ledger, an overdraft, an amount past
  `MAX_MONEY`, a misaligned or full pending tree, a publication outside the
  window, a coin past the statement's count, another sigil than the
  statement's, a coin received twice, and a credited value past `MAX_MONEY`.
- **Coin ID domains.** A sent coin's ID and a deposit's differ by kind.

In `tests/end_to_end.rs`, a slow-tier binary, through `morps` alone: the
history proved on the family `{A, P}` (D355), each step judged and proved
by its role's `Prover` over its children's files, `None` for an empty
slot, and decided by the family's `Verifier` at its role and state,
refused at the other role and at another state; a forged state through
the header's slot refused by the judge and, forged, by the verifier. The
family key, each role's rows digest and shape, and the file length of a
proof of each role are pinned (`the_key_is_pinned`).

`Receive`'s recursive verification is tested with the account's real proof
in slot 0 and a false `P` in slot 1, and the converse; `Prepare`'s with a
false account. Each lie is refused by `Prover::check` over the files
(`Error::Step`, a wrong role's file `Error::Child` at its slot), and,
forged regardless (`Prover::{unproved, forge}`, behind `testing`), by the
verifier at the opening. The false coins are an unproved `P` claiming the
coin's state, flag on and off; the group's dummy; a `P` of another batch;
a `FIN` presented as `PREP` and a `PREP` as `FIN`; and, by files, an `A`
in `P`'s slot.

The proof-system tests that used this family as a workload (the native
verifier and verifier setup against the decider, tamper sweeps, `P`'s
zero-knowledge facts and hidden-degree bounds, the bounded accumulator,
`Declared` and the census, a corrupted child, an `A`'s proof forged into
`P`'s slot, the rate sweep and the memory budgets) are `morps-snark`'s, on
a synthetic family of this one's shape (`tests/synthetic_family.rs`,
`tests/prover_memory.rs`; D361, `shielded-csv-family.md` §5.6).

Not done: a known-answer test from Python, gadget-level sweeps of every bit,
and tests against the `shielded_csv` consensus code, which has not adopted
this format (`shielded-csv-compatibility.md` §7).

---

## 9. What remains

1. The `shielded_csv` repository adopts `H` and these layouts for consensus
   and wallets.
2. The depths, tile count and batch size are placeholders until it does
   (`shielded-csv.md` §12).
3. The application layer's open items (§10, item 5).
4. **A smaller matrix.** The entries are the bits of repeated structure: a
   conditional equality of a digest into a slot is the same 258 entries at
   every tree level of every transition. A word-level CART descriptor for
   such a row family (`business-logic.md` §12, item 2) would hold each as
   one record. It changes the CART format, the decider and the prover's
   pass over the rows, so it needs its own design.

---

## 10. Decisions

Built with these:

1. **Deposit key:** `nf_dep = H_DEP_NF(ℓ)` replaces the hash-to-curve
   point, and `ReceiveDeposit` rebuilds the spec's deposit account (§2.1
   item 2, §6). No in-circuit alternative exists under the hash rule.
2. **Coin ID domain:** the spec's `H_send`/`H_dep`, as the kinds `H_SEND`
   and `H_DEP` (§2.3).
3. **Deposit coins:** a pending tree of depth `D_P = 6`, 4,096 deposit
   coins per DA block, consensus refusing more.
4. **Consensus format:** the `shielded_csv` repository adopts `H` and the
   layouts of `shielded-csv-compatibility.md` §3 (its §5 lists the
   changes). Until it does, proofs built here have no ledger to read.
5. **Inherited risks of the application layer,** unchanged here: soundness of application
   rows is a paper argument, Lean does not cover them, the hiding of the
   application witness is not separately tested, and the error budget for
   long account histories is open (`business-logic.md` §12).
