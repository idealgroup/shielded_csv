# Shielded CSV relations on `{A, P}`

> **Before the MAC change.** This document describes the relations before
> MAC-authenticated sigils. The account's layout, the seventh transition
> (Disprove), the `next` check and the published leaf are in
> [`shielded-csv-sigil-mac.md`](shielded-csv-sigil-mac.md), which is the
> current design where the two differ.

**Status:** design of steps S1/S2 of
[`shielded-csv-family.md`](shielded-csv-family.md). **S1 is built**
(D353): the relations by role, their rows checked by `rows_hold` over the
worked history. **S2 is built** (D355): the worked history proved on the
family `{A, P}` (§6, "As built (S2)"). It fixes, row by row and call
by call, how `morps-scsv` became `A`'s six transitions and `P`'s one. The
owner's decisions of [`shielded-csv-family.md`](shielded-csv-family.md)
are taken as fixed. "Today" and line numbers name the code before S1
(`35df40422`), and the witness snippets are S1's: the witnesses as they
are now, with typed path lengths, `Delivered`, `Output` and `Order` in
place of the bits and their fillers, are
[`wallet-integration.md`](wallet-integration.md) §5.4. Numbers are labelled *read* (from code or a measured table
in a doc), *on paper* (counted from the code by hand), *modelled* (scaled
from measured figures) or *measured* (pinned by S1's `the_budgets_hold`).

---

## 1. In brief

The port keeps every gadget of `morps-scsv/src/gadget.rs` unchanged and
almost every line of `morps-scsv/src/transition.rs`. Today's `receive`
becomes `credit`, the payee's half, run last by both receives. Today's
`coin_statement` loses its coin body and statement and becomes `coin_in`.
`coin_proof` and `deposit_coin` stop being transitions: their checks run
inside `receive` and `receive_deposit`, in front of `credit`. Exclude's
finalising branch is deleted, and its output selection becomes one shared
gadget, `statement`. That gadget is the single hash of a `P` statement,
used to open `σ_1` (Ratchet, Receive) and to output `σ_P` (Prepare).
Ratchet reads its prepared statement from slot 1 instead of slot 0.
Prepare is new, about 40 lines of existing calls. The one new idea is how
Receive's bit `f` gates publication (§3.5). The `Cs` cannot switch off a
gadget's internal checks, so the publication block always runs. At
`f = true` it runs over a constant self-consistent filler
(`Prepared::vacuous`), and only the two cells that tie it to the coin are
gated: the sigil digest in `σ_1`'s payload, and `ℓ_pub`. This is
[`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) §4.10's
rule "fillers, not selection". All hash counts match the family design
(§4).

**Today → family**, every function of `morps-scsv/src/transition.rs` and
`morps-scsv/src/gadget.rs` (lines *read*, doc comment included):

| file | item (lines today) | in the family | edit |
| --- | --- | --- | --- |
| `morps-scsv/src/transition.rs` | `open_account` (16–24, 9) | kept as is | — |
| | `open_record` (26–31, 6) | kept as is | — |
| | `open_records` (33–40, 8) | kept as is | used by Ratchet, Prepare, `credit` |
| | `account_of` (42–49, 8) | kept as is | — |
| | `seal` (51–56, 6) | kept as is | — |
| | `with_zero_top` (58–62, 5) | kept as is | — |
| | `order` (64–71, 8) | kept as is | — |
| | `found` (73–116, 44) | kept as is | — |
| | `Genesis`, `genesis` (118–147, 30) | kept as is | — |
| | `Tile` (149–164, 16) | kept as is | — |
| | `Exclude` struct, `Exclude::newer` (166–194, 29) | kept with edits | `finalise` field deleted (−2) |
| | `exclude` (196–276, 81) | kept with edits | finalise block 252–275 deleted (−24, of which 261–265 move to `prep_payload`); coins record not opened (+2); output `cm′` (§3.2) |
| | `Send`, `send` (278–351, 74) | kept as is | — |
| | `open_prepared` (353–364, 12) | kept with edits | takes `f` and the statement's payload; opens the `XI` record, then `σ_1` by `statement`, as child **1** (§2.5) |
| | `Prepared` (366–378, 13) | kept, one method added | `Prepared::vacuous(p)` (+22, §2.4) |
| | `check_prepared` (380–384, 5) | kept as is | Ratchet's and Receive's publication |
| | `Ratchet`, `ratchet` (386–462, 77) | kept with edits | one call changed: `open_prepared(c, &lit(false), …)` (§3.4) |
| | `CoinOpening` (464–473, 10) | kept as is | — |
| | `coin_statement` (475–510, 36) | renamed `coin_in`, edited | body and statement (497–509) deleted, `(pub_root, pub_n)` argument deleted, returns `(leaf, id)` (−14, §2.3) |
| | `CoinProof`, `coin_proof` (512–533, 22) | deleted | its rows are Receive's coin part (§3.5) |
| | `DepositCoin` struct (535–546, 12) | kept as is | the deposit half of `ReceiveDeposit`'s witness |
| | `deposit_coin` (548–577, 30) | renamed `deposit`, edited | a helper, not a transition: the `coin_statement` call and output (574–576) deleted, returns `((r, count), (pub_root, pub_n))`, generic over its witness (−2, §3.6) |
| | `Receive` struct (579–598, 20) | renamed `Credit`, edited | `stmt`, `body` deleted (−4) |
| | `Receive::newer` (600–609, 10) | moved to `Credit::newer(coin)` | the coin's ledger passed in, not read from `body` |
| | `receive` (611–675, 65) | renamed `credit`, edited | 619–623 (`stmt`, `body`) deleted; recipient, value, coin ID and anchor come from arguments (§2.2) |
| | — | new `prep_payload` | today's 261–265 as a function (+9) |
| | — | new `statement` | the one hash of a `P` statement (+17, §2.5) |
| | — | new `Receive`, `receive` | +14 struct, +14 accessors, +24 function (§3.5) |
| | — | new `ReceiveDeposit`, `receive_deposit` | +7 struct, +14 function (§3.6) |
| | — | new `Prepare`, `HistoryLeaf`, `prepare` | +20 structs, +40 function (§3.7) |
| `morps-scsv/src/gadget.rs` | `digit`, `provide_children`, `path`, `update`, `prefix`, `newest`, `free_digest`, `free_word`, `lex`, `money`, `gap_leaf`, `absent`, `InsertProof`, `insert`, `carry`, `Sighting`, `published`, `publication` (all 267 lines) | kept as is | none |

Net `morps-scsv/src/transition.rs`: about +190 −67 ≈ **+120 lines** on
paper; built, +318 −186 = **+132** (*measured*, after `rustfmt`). The
family doc's +80 for all of `morps-scsv/src` (its §5.1) counted neither
the filler nor Prepare in full.

**Left ugly** (AGENTS.md §6): `Receive` carries a whole `Prepared`, whose
`prep` is unused at `f = true` and whose publication is the filler there.
`DepositCoin` keeps the name of a deleted transition. `HistoryLeaf` has
`CoinOpening`'s shape under another name.

---

## 2. Shared pieces

### 2.1 Public statements and kind words

The public item stays `key ‖ σ`. Kind words are
`object::kind_word(k) = "SCSV" ‖ 0 ‖ 0 ‖ 0 ‖ k` at bytes 120–127
(`object::KIND_WORD`, *read*).

| proof | `σ` | kind (`morps-scsv/src/object.rs`) | produced by |
| --- | --- | --- | --- |
| `A` | `H_ACCOUNT(keys ‖ ledger ‖ coins ‖ r)` | `account::KIND = 0x05` | every `A` transition (`seal`, or `genesis`'s `found`) |
| `P`, `f = false` | `H_PREP(ξd ‖ R ‖ N)` | `prep::KIND = 0x14` | Prepare, `statement` at `¬f` |
| `P`, `f = true` | `H_FIN(R ‖ ℓ_pub.root ‖ N ‖ ℓ_pub.N)` | `fin::KIND = 0x17` | Prepare, `statement` at `f`: a leaf of the account's history tree |
| retired | — | `coin_stmt` `0x0D`, `coin` `0x18` | none: both `object!` entries are deleted (−5 lines), and the numbers are not reused |

`PREP` and `FIN` share two fields at the same bytes. These are *read* from
`morps-scsv/src/object.rs`, and `receive` relies on them:

| bytes | `prep` | `fin` |
| --- | --- | --- |
| 0–31 | `XI` | `R` |
| 32–63 | `R` | `PUB_ROOT` |
| 64–71 | `N` | `N` |
| 72–79 | zero | `PUB_N` |

So `N` is read at one place for both kinds. A `const` assertion,
`prep::N.byte == fin::N.byte && prep::N.len == fin::N.len`, sits beside
`receive`.

`coin_id::SEND = 0x11` and `coin_id::DEP = 0x12` stay as they are.

### 2.2 `credit`: the payee's half (Receive and ReceiveDeposit)

`credit` is today's `receive` (`morps-scsv/src/transition.rs`, 611–675) with the coin
passed in:

```rust
/// Credit the coin `leaf`, of ID `id`, published at `(pub_root, pub_n)`, to
/// the account child 0 opens: its new commitment (docs/shielded-csv-compatibility.md §4.9).
fn credit<C: Cs>(
    cs: &mut C,
    p: &Params,
    leaf: &Preimage,                       // the OUT_COIN record coin_in opened
    id: &Out<B<C>>,                        // H_SEND(tag) or H_DEP(tag)
    (pub_root, pub_n): (&[B<C>], &[B<C>]), // ℓ_pub: the coin's ledger
    w: impl Fn(&C::Witness) -> &Credit + Copy,
    coin: impl Fn(&C::Witness) -> LedgerRef + Copy, // ℓ_pub natively, for `newer`
) -> Out<B<C>>
```

`Credit` is today's `Receive` struct without `stmt` and `body`:
`{ account, address_r, insert, state_is_older, history, r }`.
`Credit::newer(&self, coin: LedgerRef) -> (Vec<u8>, Vec<u8>)` is today's
`Receive::newer`, taking `coin` where it read `body`'s anchor.

| step (rule) | today's lines | edit | hashes | pool bits (*on paper*) |
| --- | --- | --- | --- | --- |
| `receive.open`: `open_account`, `child_is(0, cm)`, `open_records` | 614–617 | witness `move \|x\| &w(x).account` | 4 | 0 |
| `receive.address`: `H_ADDRESS(id ‖ r_addr) = recipient` | 625–632 | `recipient = leaf.read(out_coin::RECIPIENT)` | 1 | 0 |
| `receive.replay`: `gadget::insert` of the coin ID, count + 1 | 634–642 | `key = id.bits()` | 51 | 560 + 64 |
| `receive.history`: `order`, `gadget::prefix` | 644–651 | `anchor = [pub_root, pub_n].concat()`; `newer` from `Credit::newer(coin(x))` | 33 (the new ledger record, then 32) | 1 + 80 |
| `receive.amount`: `balance + value`, `money` | 653–659 | `value = leaf.read(out_coin::VALUE)` | 0 | 51 + 51 |
| `receive.seal`: ledger′, coins′, `seal` | 661–674 | returns `out` instead of `cs.output(&out)` | 2 | 0 |
| **total** | | | **91** | **807** |

The labels stay `receive.*` in both receives. AGENTS.md §2: "an
assertion moved into shared code keeps its label".

**`credit` runs last.** `testing::account_of` and `advance` take a step's
new records from `Filled::last`, the last payload hashed of each kind.
`deposit` hashes a keys, ledger and coins record of its own, the deposit
account's (`found`). So the payee's records must be hashed after it. Both
receives call `credit` after their coin part.

### 2.3 `coin_in`: leaf, path and ID

```rust
/// The coin at an index below `n` of the pending tree `(r, n)`, and its ID
/// under kind `id_kind` (docs/shielded-csv-compatibility.md §§3.4, 4.7).
fn coin_in<C: Cs>(cs: &mut C, id_kind: u8, (r, n): (&[B<C>], &[B<C>]),
                  w: impl Fn(&C::Witness) -> &CoinOpening + Copy) -> (Preimage, Out<B<C>>)
```

It is today's `coin_statement` lines 485–496 unchanged: the `OUT_COIN`
record from the witness, `i` as `2·D_P` free bits, `gadget::path`,
`eq(root, r)` and `lt(i, n)`, then `H_{id_kind}(tag)`. Lines 497–509 are
deleted (the `coin` body and the `coin_stmt`). It returns
`(leaf, coin_id)`. Its cost is 1 + `D_P` + 1 = **8 hashes** and 12 + 6 +
64 = 82 pool bits (*on paper*).

### 2.4 The publication block and its filler

The block is today's `check_prepared` (380–384) over today's
`gadget::publication`, unchanged. It is 58 hashes: `published` 26
(sigil leaf 1, `D_S` path 8, block 1, `newest` 16) and `prefix` 32
(`2·D_L`). It uses 696 pool bits (*on paper*). It returns `ℓ_pub`, the
ledger whose newest block holds the sigil.

**Why the block is not gated.** `when_equal` gates one equality. The
publication's other checks are unconditional rows of the word gadgets:
`eq`, `all_zero`, the carry and borrow of `add`, `sub`, `lt` and `le`, and
`prefix`'s sibling equalities (`morps-snark/src/recursion/app/gadget.rs`,
`morps-scsv/src/gadget.rs`, *read*). `Cs` has no way to switch them off.
Adding one would mean a gated twin of every word gadget, or a gate
argument through `published`, `newest` and `prefix`. That is two
implementations, or a flag through shared code.

**So every Receive runs the block.** The block's inputs are the `XI`
record (from the witness) and the sighting and prefix path (from the
witness). Its output is `(root, n)`. They reach the rest of the step
through exactly two cells:

1. the `XI` digest set into `σ_1`'s payload at `¬f` (`statement`, §2.5);
2. `ℓ_pub`, chosen from `(root, n)` at `¬f` (`mux`, §3.5).

At `f = true` both are deselected. The block then binds nothing, and the
wallet fills it with a constant publication that satisfies it:

```rust
impl Prepared {
    /// A publication of nothing (docs/shielded-csv-relations.md §2.4): a
    /// sigil whose anchor is a ledger of one block, published in the second.
    /// Receive's publication witness at f = true. Holds at every network (B >= 1).
    pub fn vacuous(p: &Params) -> Self
}
```

- **The ledger.** A `Tree::new(D_L, &p.z)` with `Payload::new(block::KIND)`
  at leaf 0 is the anchor `t = (1, root₁)`.
- **The sigil digest.** `xi = Payload::new(xi::KIND)` with
  `ANCHOR_ROOT = root₁` and `ANCHOR_N = 1`. Its `NF` and `CM` are zero.
- **The sigil.** A sigil leaf `(XI = xi.digest())` sits at index 0 of a
  `Tree::new(D_S, &p.z)`. Block 1 is `Payload::new(block::KIND)` with that
  `SIGIL_ROOT`, set at leaf 1, which gives `(2, root₂)`.
- **The `Sighting`.** Sigil index 0, `sigil_path` its path, `published`
  `(2, root₂)` and `newest_path` the path of leaf 1.
- **The `PrefixPath`.** `old` is `anchor.path(1)` and `new` is
  `ledger.path(1)`, as `testing::History::history(1, 2)` builds it.
- **The `prep`.** `Payload::new(prep::KIND)`, unused.

It meets `lt(1, 2)` and `le(2, 1 + B)` when `B ≥ 1` (*on paper*). It is
built from `tree::Tree` alone, about 22 lines in `morps-scsv/src/transition.rs`. It is
pure: no IO (AGENTS.md §6).

At `f = true` the block's 59 hashes (`XI` and the publication) are spent
on the filler. The count is still 159. The family doc's "their slots are
free" holds in the sense that nothing of the coin is in them.

### 2.5 `statement`: one hash of a `P` statement

```rust
/// A `P` statement as one hash (docs/shielded-csv-relations.md §2.5): the
/// witness's payload, which is the PREP payload `prepared` where `¬f`, and of
/// kind FIN where `f`.
fn statement<C: Cs>(
    cs: &mut C,
    f: &B<C>,
    prepared: impl FnOnce(&mut C, &Preimage) -> Vec<B<C>>, // 1,024 bits
    w: impl Fn(&C::Witness) -> Payload + Copy,
) -> (Preimage, Out<B<C>>) {
    let whole = Field::new(0, PAYLOAD_BYTES);
    let mut s = Preimage::node(cs);
    s.input(cs, whole, move |x| w(x).0.to_vec());
    let bits = prepared(cs, &s);
    let keep = not(cs, f);
    s.set_when(cs, &keep, whole, &bits);
    let word = lits(cs, &kind_word(fin::KIND));
    s.set_when(cs, f, KIND_WORD, &word);
    let d = s.finish(cs);
    (s, d)
}

/// The PREP payload over the sigil digest `xi` and the pending tree `(r, n)`.
fn prep_payload<C: Cs>(cs: &C, xi: &[B<C>], r: &[B<C>], n: &[B<C>]) -> Vec<B<C>> // today's exclude 261–265
```

This is today's `exclude.finalise` output (266–274) with the second
`set_when` narrowed to the kind word.

- **Under `Fill`**, `input` writes the witness's payload. `set_when`
  overwrites it with the `PREP` layout at `¬f`, and writes the `FIN` word
  at `f` (`Fill::bind_when`, `morps-snark/src/recursion/app/cs.rs`, *read*).
- **Under `Shape`**, the two `set_when`s are `when_equal` rows: 8 rows for
  the whole payload and 1 for the kind word (*on paper*).
- **Cost**: 1 hash, 0 pool bits.

Bytes the rows do not name are not pinned (`Kind::Node`). An opened `σ_1`
is a `P` output, so collision resistance makes the opened payload equal
to `P`'s whole payload.

**Its two uses.**

- **Opening `σ_1`** (Ratchet, Receive), in `open_prepared`:
  - the `XI` record is `inputs(cs, xi::KIND, xi::FIELDS, …)`, `xi_d` its
    digest;
  - `prepared` is
    `|c, s| prep_payload(c, xi_d.bits(), &s.read(c, prep::R), &s.read(c, prep::N))`.
    At `¬f` this binds the kind word to `PREP`, bytes 0–31 to `ξd`, and
    bytes 72–119 to zero. `R` and `N` are the payload's own bits, so their
    rows are trivial;
  - then `child_is(1, &d)`;
  - it returns `(s, x, xi_d)` as today's function does.
- **Outputting `σ_P`** (Prepare): `prepared` is the `PREP` payload over
  Prepare's own `ξd` and the coins record's `(R, N)`. At `f` the witness
  gives the `FIN` leaf's payload.

**`f` is the kind of the opened digest.** At `¬f` the opened payload's
kind word is `PREP`'s. At `f` it is `FIN`'s. `σ_1` is a `P` output, which
is a `PREP` or `FIN` payload with that kind word (Prepare runs the same
gadget). A prover that takes `f` against the coin's kind must open
`σ_1 = H(m)` with an `m′ ≠ m` (the kind words differ), which is a
collision. A dummy's `σ_1 = 0` needs a preimage of zero, and roles keep
an `A` out of slot 1 ([`shielded-csv-family.md`](shielded-csv-family.md)
§4.2). So `f` is fixed by the child: the prover cannot choose it.

---

## 3. Per transition

The class is `ACCOUNT_CLASS = Class { hashes: 256, lg_t: 3 }` for `A` and
`PREPARE_CLASS = Class { hashes: 32, lg_t: 0 }` for `P`. Pool bits count
down from slot `hashes − 2`, and slot `hashes − 1` holds the selector
(`Alloc::new`, `morps-snark/src/recursion/app/cs.rs`, *read*). A pool slot is 1,024 bits. Row counts of
today's blocks are *read* from
[`shielded-csv-implementation.md`](shielded-csv-implementation.md) §5. The
row box of a transition block is `2^{12}` rows, less the header's 10 and
one spare (`Builder::build`, *read*): a block may hold 4,085. Anything
over 3,800 is flagged at risk.

### 3.1 Genesis (`A`, index 0)

- **Children:** slot 0 a dummy, slot 1 a dummy. Opens nothing.
- **Witness:** `Genesis { ledger: LedgerRef, salt: [u8; 32], p: Nf, next: Nf, r: [u8; 16] }`, unchanged.
- **Steps:** `transition::genesis` unchanged. `found` makes 4 hashes (ID,
  keys, ledger, coins) and the commitment 1.
- **Totals:** **5 hashes**, 2 pool slots (*read*, `the_budgets_hold`), 106
  rows (*read*). Fits 256 and the box.
- **Edits:** none.

### 3.2 Exclude (`A`, index 1)

- **Children:** slot 0 the account's `A`, opened as `ACCOUNT`
  (`child_is(0, cm)`). Slot 1 a dummy.
- **Witness:** `Exclude { account: Account, to: LedgerRef, to_is_newer: bool, history: PrefixPath, tiles: Vec<Tile>, r: [u8; 16] }`. The `finalise` field is deleted.
- **Steps:**

| rule | call | hashes |
| --- | --- | --- |
| `exclude.open` | `open_account`, `child_is(0)`, `open_record` for keys, `open_record` for ledger (**not** coins) | 3 |
| `exclude.history` | the new ledger record `nl`, `order`, `gadget::prefix` | 1 + 32 |
| `exclude.tile` / `.absent` / `.coverage`, ×3 | block record, `path` (`D_L`), `absent` (gap leaf 1 + `D_W` path 15) | 3 × 33 = 99 |
| `exclude.seal` | `carry`, `nl.finish`, `seal` | 1 (`nl`'s hash is allocated above) |
| output | `cs.output(&cm2)` | — |

- **Totals:** 3 + 33 + 99 + 1 = **136 hashes** at `D_W = 15` (D364; 121
  at the depth 10 this section was written at). Pool:
  today 3 slots (*read*); one bit fewer (the finalise bit), about 2,651
  bits, so **3 slots** (*on paper*).
- **Rows:** 3,566 (*read*) less the finalise block and the coins opening.
  The finalise block is about 28 rows: `when_equal` on 320 bits 3, `XI` 8,
  two whole-payload `set_when`s 16, `f` 1. The coins opening is about 5.
  So ≈ 3,530 (*modelled*); **3,534** (*measured*) at `D_W = 10`, and
  **3,670** at `D_W = 15` (*measured*, D364: five path levels a tile, each
  8 packed rows and 2 index bits' rows, plus 16). It is the longest `A`
  block, under 3,800.
- **Edits:**
  1. Line 203: `let [k, l, old] = open_records(…)` becomes two
     `open_record` calls (keys and ledger, from `acct.read(account::KEYS)`
     and `acct.read(account::LEDGER)`), +2.
  2. Line 250: `let (sealed, cm2) = seal(…)` becomes `let (_, cm2) = …`.
  3. Lines 252–275 deleted, and the function ends `cs.output(&cm2)`.
     Lines 261–265 move to `prep_payload`.
  4. The doc comment (196–197): "Move the anchor over `TILES` tiles"
     (§4.2). Prepare is "Exclude to `ℓ = newer`, then Prepare".
  5. `Exclude.finalise` deleted.

### 3.3 Send (`A`, index 2)

- **Children:** slot 0 the account's `A`, opened as `ACCOUNT`. Slot 1 a
  dummy.
- **Witness:** `Send { account, coins: Vec<Payload>, pending_path: Path, r }`, unchanged.
- **Steps:** `transition::send` unchanged. That is open 2, 16 coin leaves,
  batch nodes 4 + 1, the `update` 2 × 4 = 8 (`D_P − BATCH_HEIGHT` levels),
  the coins record 1 and the seal 1.
- **Totals:** **33 hashes**, 3 pool slots (*read*), 1,993 rows (*read*).
- **Edits:** none.

### 3.4 Ratchet (`A`, index 3)

- **Children:** slot 0 a dummy. Slot 1 the account's own `P` at
  `f = false`, opened as `PREP` (`open_prepared` at constant `f = false`,
  `child_is(1)`). The account is opened under `ξd.cm` as today, not
  through a child.
- **Witness:** `Ratchet { prepared: Prepared, account: Account, history_path: Path, next: Nf, r }`, unchanged. `prepared` is the sender's real publication.
- **Steps:**

| rule | call | hashes | slots |
| --- | --- | --- | --- |
| `ratchet.open` | `open_prepared(c, &c.lit(false), \|w\| &w.prepared, \|w\| w.prepared.prep)`: `XI`, then `statement`, then `child_is(1)` | 2 | 0, 1 |
| `ratchet.publication` | `check_prepared` | 58 | 2–59 |
| `ratchet.state` | `open_account`, `eq(cm, xi.CM)`, `open_records`, `eq(xi.NF, keys.NF)` | 4 | 60–63 |
| `ratchet.history` | the `FIN` record over `(R, ℓ_pub.root, N, ℓ_pub.N)`, `update` from `Z_0` at `F` (`D_H` levels × 2) | 1 + 24 | 64–88 |
| `ratchet.seal` | keys′, ledger′, coins′, `seal` | 4 | 89–92 |

- **Totals:** 2 + 58 + 4 + 25 + 4 = **93 hashes** (family: 93 ✓). 1 pool
  slot (772 bits, *on paper*; today 1, *read*). Rows: 1,442 (*read*),
  plus about 3 for `statement`'s 9 rows against today's `prep` record's
  6, so ≈ 1,445 (*modelled*); **1,445** (*measured*).
- **The `PREP` digest at `f = false`.** With `f` the constant `false`,
  `not(f)` is the constant one, so the whole-payload `set_when` is an
  equality. The `FIN` kind-word `set_when` is one row that always holds.
  A `FIN` `P` in slot 1 is refused: its digest is not a `PREP` payload's
  (§2.5).
- **Invariant H.** Every `FIN` leaf was appended by a Ratchet whose
  publication check held. Ratchet is the only transition that writes the
  history root: `ratchet.history`'s `update`. Genesis and the deposit
  account start it at `Z_{D_H}`, and `credit`, `exclude` and `send`
  `carry` it (*read*). The leaf it appends holds the `(root, n)` that
  `check_prepared` returned in the same step. So a `FIN` leaf's `ℓ_pub` is
  a ledger in which this account's sigil was published within the window
  after its anchor.
- **Edits:**
  1. Line 405 becomes the `open_prepared` call above. The slot moves from
     0 to 1 inside `open_prepared`.
  2. Line 413 is unchanged.
  3. The hash order inside `ratchet.open` swaps: `XI` first, then the
     statement. `XI`, the statement and the publication stay at slots
     0–59, the same as Receive's (§3.5). That keeps
     [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md)
     §4.10's "the same hash slots for the same gadget".

### 3.5 Receive (`A`, index 4)

- **Children:**
  - slot 0, the payee's `A`, opened as `ACCOUNT` in `credit`;
  - slot 1, the coin's `P` of either kind, opened by `statement` as `PREP`
    at `¬f` and as `FIN` at `f`.
- **Witness:**

```rust
pub struct Receive {
    /// The payee's side.
    pub credit: Credit,
    /// σ_1 is a FIN statement: the sender has ratcheted.
    pub finalised: bool,
    /// σ_1's payload at f; `Payload::new(fin::KIND)` at ¬f.
    pub fin: Payload,
    /// At ¬f: σ_1's PREP payload, its XI payload and their publication; at f: `Prepared::vacuous(p)`.
    pub prepared: Prepared,
    /// The coin in the statement's pending tree.
    pub coin: CoinOpening,
}
impl Receive {
    fn statement(&self) -> Payload;     // fin if finalised, else prepared.prep
    fn ledger_pub(&self) -> LedgerRef;  // fin's (PUB_ROOT, PUB_N) if finalised, else prepared.sighting.published
}
```

- **Steps** (hash slots *on paper*):

| rule | call | hashes | slots | pool bits |
| --- | --- | --- | --- | --- |
| `receive.coin` | `f = c.free(1, finalised)`; `open_prepared(c, &f, \|w\| &w.prepared, Receive::statement)` | 2 | 0, 1 | 1 |
| `receive.publication` | `check_prepared(c, p, &x, &xi_d, \|w\| &w.prepared)` → `(root, n)` | 58 | 2–59 | 696 |
| `receive.coin` | the selection (below) | 0 | — | 576 |
| `receive.membership` | `coin_in(c, coin_id::SEND, (&r, &count), \|w\| &w.coin)` | 8 | 60–67 | 82 |
| `receive.*` | `credit(c, p, &leaf, &id, (&pub_root, &pub_n), \|w\| &w.credit, Receive::ledger_pub)` | 91 | 68–158 | 807 |
| output | `cs.output(&out)` | — | — | — |

- **The selection, completely.** `s` is `σ_1`'s preimage:

| cell | `¬f` (a `PREP` coin) | `f` (a `FIN` coin) | how |
| --- | --- | --- | --- |
| kind word of `s` | `PREP` | `FIN` | `statement`'s two `set_when`s |
| `s` bytes 0–31 | `ξd` (the `XI` record's digest) | free (the `FIN` payload's `R`) | `set_when(¬f, whole, …)` |
| `r`, the pending root | `s.read(prep::R)` (bytes 32–63) | `s.read(fin::R)` (bytes 0–31) | `r = c.mux(&f, fin_r, prep_r)`, 256 bits |
| `count` | `s.read(prep::N)` | `s.read(fin::N)`, the same bytes | a plain read, no mux (§2.1) |
| `pub_root` | `root` from `check_prepared` | `s.read(fin::PUB_ROOT)` (bytes 32–63) | `c.mux(&f, …, &root)`, 256 bits |
| `pub_n` | `n` from `check_prepared` | `s.read(fin::PUB_N)` (bytes 72–79) | `c.mux(&f, …, &n)`, 64 bits |
| the publication block's 59 hashes | the sender's real publication | `Prepared::vacuous(p)`, bound to nothing (§2.4) | unconditional rows |

  The reads come first, then the muxes, to keep `&mut c` single.

- **Totals:** 2 + 58 + 8 + 91 = **159 hashes** (family: 159 ✓). A
  finalised coin's own work is 1 + 8 + 91 = 100 of them (family: 100 ✓).
  Pool: 1 + 696 + 576 + 82 + 807 = 2,162 bits, **3 slots** (*on paper*).
  So 159 + 3 + 1 = 163 of 256, with 93 free.
- **Rows** (*modelled*). Today's Receive 1,891 plus CoinProof 1,170. Less
  about 25 for the coin body, the coin statement and their openings
  (`coin_statement` 497–509, `receive` 619–623). Plus about 13: the three
  muxes are 10 (`mux` is 4 rows per 256 bits,
  [`shielded-csv-implementation.md`](shielded-csv-implementation.md) §4),
  and `statement` over the `prep` record about 3. That is ≈ 3,050;
  **3,045** (*measured*). Under 3,800.
- **Argument.** `f` cannot be chosen independently of the coin's `P`
  (§2.5). At `¬f`, publication binds `ξd = s[0..32]` and the coin's
  `ℓ_pub`. At `f`, `ℓ_pub` and `(R, N)` are the `FIN` leaf's, which by
  Invariant H (§3.4) carry a publication check that held.
- **Edits:** new function (+24) and struct (+28 with accessors) from the
  calls above. Nothing of today's `receive` remains outside `credit`.

### 3.6 ReceiveDeposit (`A`, index 5)

- **Children:** slot 0 the payee's `A`, opened as `ACCOUNT` in `credit`.
  Slot 1 a dummy.
- **Witness:** `ReceiveDeposit { credit: Credit, deposit: DepositCoin }`,
  where `DepositCoin` is today's
  `{ ledger, deposits, sighting, coin: CoinOpening }`.
- **Steps:**

| rule | call | hashes | pool bits |
| --- | --- | --- | --- |
| `deposit.account` | `deposit(c, p, \|w\| &w.deposit)`: today's 552–564 (`nf_dep`, `found`, the commitment) | 1 + 4 + 1 | 704 |
| `deposit.publication` | inside `deposit`: today's 566–572 (`XI`, `gadget::published`) → `(pub_root, pub_n)` | 1 + 26 | 424 |
| `deposit.coin` | `coin_in(c, coin_id::DEP, (&r, &count), \|w\| &w.deposit.coin)` | 8 | 82 |
| `receive.*` | `credit(c, p, &leaf, &id, (&pub_root, &pub_n), \|w\| &w.credit, \|w\| w.deposit.sighting.published)` | 91 | 807 |

- **Totals:** 33 + 8 + 91 = **132 hashes** (family: 132 ✓). Pool:
  1,128 + 82 + 807 = 2,017 bits, **2 slots** (*on paper*). That is 31
  bits under the 2,048 of two slots, so 3 if the count is off. Either way
  it fits.
- **Rows:** 1,891 + 563 − about 25 ≈ 2,430 (*modelled*); **2,425**
  (*measured*).
- **Edits:** `deposit_coin` becomes `deposit`:
  1. its signature is generic over a witness closure
     `w: impl Fn(&C::Witness) -> &DepositCoin + Copy`;
  2. lines 574–576 are deleted;
  3. it returns `((r, count), (pub_root, pub_n))`.

  `receive_deposit` is new: the three calls above, +14.

### 3.7 Prepare (`P`, its only transition, index 0)

- **Children:** slot 0 the account's latest `A`, opened as `ACCOUNT`
  (`child_is(0)`). Never a dummy.
- **Witness:**

```rust
pub struct Prepare {
    pub account: Account,
    /// The output is a past finalisation (f), not the pending tree.
    pub finalised: bool,
    /// At f the leaf named; at ¬f `HistoryLeaf::unused()`.
    pub leaf: HistoryLeaf,
}
pub struct HistoryLeaf { pub fin: Payload, pub index: u64, pub path: Path }
impl HistoryLeaf { pub fn unused() -> Self } // FIN zero payload, index 0, D_H levels of zero digests
```

- **Steps:**

| rule | call | hashes | slots | pool bits |
| --- | --- | --- | --- | --- |
| `prepare.open` | `open_account`, `child_is(0, cm)`, `open_records` → `k, l, old` | 4 | 0–3 | 0 |
| `prepare.prep` | `f = c.free(1, finalised)`; `keep = not(f)`; `c.when_equal(&keep, anchor, state)` (the ledger record's `ANCHOR_*` against `STATE_*`, 320 bits); `XI` record = `kinded(xi)` with `NF = k.NF`, `CM = cm`, `ANCHOR_* = anchor` | 1 | 4 | 1 |
| `prepare.output` | `statement(c, &f, \|c, _\| prep_payload(c, xi_d, R, N), \|w\| w.leaf.fin)`, with `(R, N)` = `old`'s `PENDING_*` | 1 | 5 | 0 |
| `prepare.fin` | `j = c.free(2·D_H, index)`; `root = gadget::path(d.bits(), &j, \|w\| &w.leaf.path)`; `c.when_equal(&f, &root, &l.read(HISTORY_ROOT))`; `lt(with_zero_top(j), add(F, with_zero_top([keep])))` with `F = l.read(HISTORY_N)` | 12 | 6–17 | 24 + 12 + 64 + 64 |
| output | `cs.output(&d)` | — | — | — |

- **Both branches:**
  - **`f = false`:** `anchor = ledger_state` is enforced. `σ_P = H_PREP(ξd ‖ R ‖ N)`
    with `ξd = H_XI(nf_cur ‖ σ_0 ‖ anchor)`. The path runs over the
    unused leaf: `gadget::path`'s only failing check is its caller's root
    equality (*read*: its internal `set_when`s are satisfied by `Fill`'s
    own writes), which is gated off. The bound is `j < F + 1`, met at
    `j = 0`.
  - **`f = true`:** `σ_P` is the witness's `FIN` payload with the `FIN`
    kind word, and it is a leaf at `j < F` of `(HISTORY_ROOT, F)`. The
    anchor gate is off, and `XI` is hashed and read by nothing.
  - **Why `f` matches the kind.** At `f` the output's kind word is `FIN`
    by `set_when`. At `¬f` the whole payload is `PREP`'s.
  - **Why the payload is real at `f`.** Only Ratchet's `FIN` records are
    history leaves (Invariant H), so collision resistance makes the
    payload a real one at `f`.
- **Totals:** 4 + 1 + 1 + 12 = **18 hashes** (family: 18 ✓). Pool: 165
  bits, **1 slot** (*on paper*). So 18 + 1 + 1 = 20 of 32, and `Alloc`'s
  bound holds (`next_hash ≤ pool_hash = 30`). With 18 hashes the class
  cannot be 16, so it is 32 (`Builder::new` takes a power of two).
- **Rows** (*modelled*, from [`shielded-csv-implementation.md`](shielded-csv-implementation.md) §4):

  | part | rows |
  | --- | --- |
  | openings | ≈ 18 |
  | anchor gate | 3 |
  | `XI` | 8 |
  | `statement` | 9 |
  | path (12 levels × 9) | 108 |
  | root gate | 2 |
  | `add` and `lt` (64 AND rows each) | 128 |
  | **total** | **≈ 280** |

  Measured: **276** rows. So `lg_rows = 9` (`Builder::build`: no header
  at one transition).
- **What Prepare moves.** `ξd` is over `cm = σ_0`, not over a `cm′` that
  the step seals: the sealing hashes stay in Exclude. Ratchet opens the
  account under `ξd.cm` as before.

---

## 4. Row and slot budget

Every figure is *measured* and pinned by `the_budgets_hold`; each
matches the design's paper count, and the rows are within 6 of the
model.

| artifact | transition | index | hashes | pool slots | total of the class | rows | entries | class | `lg_t` |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `A` | Genesis | 0 | 5 | 2 | 8 | 106 | 8,633 | 256 | 3 |
| `A` | Exclude | 1 | 136 | 3 | 140 | 3,670 | 323,775 | 256 | 3 |
| `A` | Send | 2 | 33 | 3 | 37 | 1,993 | 62,202 | 256 | 3 |
| `A` | Ratchet | 3 | 93 | 1 | 95 | 1,445 | 243,550 | 256 | 3 |
| `A` | Receive (both `f`) | 4 | 159 | 3 | 163 | 3,045 | 446,728 | 256 | 3 |
| `A` | ReceiveDeposit | 5 | 132 | 2 | 135 | 2,425 | 350,947 | 256 | 3 |
| `P` | Prepare (both `f`) | 0 | 18 | 1 | 20 | 276 | 33,424 | 32 | 0 |

"Total of the class" counts hashes, pool slots and the selector's slot.
`A`'s padding slot holds 1 row and its header 10.

**`A`'s selector layout** (`Builder::build`, *read*). Six transitions
need `(6 + 1).next_power_of_two() = 8` slots, so `lg_t = 3`:

| slot | holds |
| --- | --- |
| 0–5 | Genesis, Exclude, Send, Ratchet, Receive, ReceiveDeposit (`index::*`) |
| 6 | padding: one row that cannot hold |
| 7 | the header, whose rows bind the one-hot |

The selector's bits sit in hash 255's payload, in lanes `SEL` 0, `IDX` 1
and `NODE` 2–3. Its rows occupy the first 10 row indices of every slot.

`lg_rows = ⌈log₂(10 + 3,670 + 1)⌉ = 12` (*measured*), as today. Exclude
stays the longest block.

**`P`**: one transition, so `lg_t = 0`. There is no header and no padding
slot, and `transition_holds` selects block 0 always. `Fill` still writes
`fill_selector(…, 0, 0)` into hash 31's payload, and no row reads it.
`lg_rows = 9` (*measured*).

**A step's bytes** (*read*: `Step` is a 32-byte state and one 128-byte
payload a hash; `morps/tests/library.rs` `bytes`): `A` is
32 + 256·128 = 32,800 B, and `P` is 32 + 32·128 = 4,128 B. Today's is
16,416 B.

**Application files** (*modelled* before S1). Today's rows are
1,146,868 bit-form entries (*read*, implementation §5); `A`'s are
1,435,881 and `P`'s 33,424 (*measured*, the table above; `A`'s 1,404,813
at `D_W = 10`). By transition
the model was:

| transition | entries |
| --- | --- |
| Exclude | ≈ 294k |
| Receive (Receive + CoinProof − about 8k) | ≈ 443k |
| ReceiveDeposit (Receive + DepositCoin − about 8k) | ≈ 348k |
| Ratchet | ≈ 244k |
| Send | 62k (read) |
| Genesis | 9k (read) |
| **`A`** | **≈ 1.40 M, +22%** |

The application's rows add 0.65 MB to an SC file today (*read*,
[`family-setup.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-setup.md) §5.3). So `A`'s adds about
**0.79 MB** to the SC file that carries group 0's application. `P`'s
Prepare is about 36k entries: a 12-level path at about 2,070 a level
(*read*, implementation §5), plus about 11k. That adds about **20 KB** to
`P`'s SC file. Neither is measured. G1 decides which file holds `A`'s
rows ([`shielded-csv-family.md`](shielded-csv-family.md) §2.2).

---

## 5. Crate changes for S1 (relations by role, no proof)

### 5.1 `morps-scsv/src/lib.rs`

- `HASHES`, `LG_T` and `CLASS` are replaced by
  `pub const ACCOUNT_CLASS: Class = Class { hashes: 256, lg_t: 3 }` and
  `pub const PREPARE_CLASS: Class = Class { hashes: 32, lg_t: 0 }`.
- `index`:
  - `GENESIS 0`, `EXCLUDE 1`, `SEND 2`, `RATCHET 3`, `RECEIVE 4`,
    `RECEIVE_DEPOSIT 5`;
  - `PREPARE 0`, documented as `P`'s;
  - `COIN_PROOF` and `DEPOSIT_COIN` deleted.
- `rows` is split in two:
  - `pub fn account_rows(p: &Params) -> Arc<AppRows>`:
    `Builder::new(ACCOUNT_CLASS.hashes)`, with `genesis`, `exclude`,
    `send`, `ratchet`, `receive` and `receive_deposit` in index order;
  - `pub fn prepare_rows(p: &Params) -> Arc<AppRows>`:
    `Builder::new(PREPARE_CLASS.hashes)`, with `prepare`.
- `step!` takes the class and the arity:
  `($(#[$doc:meta])* $name:ident, $relation:ident, $w:ty, $class:expr, $k:literal, $index:expr)`,
  and its body is `pub fn $name(p: &Params, w: &$w, children: [Digest; $k]) -> Result<Filled, Refused> { transition::$relation(Fill::new($class, w, &children, &[], $index), p) }`.
- The steps:
  - `genesis_step`, `exclude_step`, `send_step`, `ratchet_step`,
    `receive_step` and `receive_deposit_step` take
    `ACCOUNT_CLASS, 2`;
  - `prepare_step` takes `PREPARE_CLASS, 1, index::PREPARE`;
  - `coin_proof_step` and `deposit_coin_step` are deleted.
- The module header becomes "six transitions of `A` and one of `P`".
- About +8 lines net.

### 5.2 `morps-scsv/src/object.rs`

`coin_stmt` and `coin` are deleted (−5). The retired numbers are recorded
in [`shielded-csv.md`](shielded-csv.md) §1.3, not in code (AGENTS.md §9).

### 5.3 `morps-scsv/src/transition.rs`

As §1's table and §3. Net about +120 lines.

### 5.4 `morps-scsv/src/testing.rs`

- **`Witness`** is one enum of the seven: `Genesis`, `Exclude`, `Send`,
  `Ratchet`, `Receive`, `ReceiveDeposit`, `Prepare`. It has
  `fn role(&self) -> Role` with `pub enum Role { Account, Prepare }`.
  - `Role::arity()` is 2 or 1. `Role::class()` is `ACCOUNT_CLASS` or
    `PREPARE_CLASS`.
  - `index()` is as today.
  - `fill(&self, p, children: &[Digest])` converts the slice to the
    role's array (`try_into`) and calls the `*_step`.

  It is one enum, not the family doc's two-level `Account(..)`,
  `Prepare(..)`. The tests then match one level deep. The role is still a
  method that the case names.
- **`Case`** becomes `children: Vec<Option<usize>>` and
  `states: Vec<Digest>`, of the role's arity, as `Fill::new` and
  `rows_hold` take a slice. `History::run` takes `&[Option<usize>]`.
- **`prepared(f)`** stays and checks a Prepare at `f = false`. It reads
  that step's `XI` and coins records.
- **New helpers:**
  - `fin_leaf(f) = record(f, fin::KIND)`, the `FIN` payload a Ratchet
    appended;
  - the history's `a_hist` tree supplies each `HistoryLeaf`.
- **`history()`** is the table of §6, with `Prepared::vacuous(&p)` for the
  `f = true` receive.
- `account_of`, `advance`, `prepared` and `fin_leaf` are public, for the
  tests; `History::run` asserts a child for each of the role's.
- Built: +171 −138 (*measured*).

### 5.5 `morps-scsv/src/tests.rs`

**The fixture.** `Fixture { p, cases, account: Arc<AppRows>, prepare: Arc<AppRows> }`,
with `fn app(c: &Case) -> &AppRows` chosen by role.

**Tests kept, with edits:**

| test | edit |
| --- | --- |
| `the_hash_is_sha3_of_the_payload_and_the_tag` | none |
| `every_honest_step_satisfies_its_rows` | `rows_hold(app(c), …, &c.states)`; 18 cases (§6) |
| `a_moved_bit_breaks_the_rows` | the pool flip at `c.witness.role().class().hashes − 2` |
| `the_state_is_bound` | on `bob.receive` |
| `the_budgets_hold` | per role (below) |
| `the_headers_slot_holds_of_nothing` | on `bob.receive`, `A` only (`P` has no header) |
| `genesis_needs_a_ledger`, `a_send_refuses` | none |
| `exclude_refuses` | none: no test sets `finalise` |
| `a_ratchet_refuses` | children `[0, σ]` (slot 1); its seven refusals keep their rules (§3.4: the `XI` edit still fails at `ratchet.open`, since `statement` and `child_is` run before the publication) |
| `a_coin_id_names_its_kind` | compares `case("bob.receive").filled.of(coin_id::SEND)` with `case("alice.deposit").filled.of(coin_id::DEP)` instead of the coin bodies |

**`the_budgets_hold`, per role.** For `A`, the rows are
`("alice.genesis", 5, 2)`, `("alice.send", 33, 3)`,
`("alice.exclude", 136, 3)`, `("alice.ratchet", 93, 1)`,
`("bob.receive", 159, 3)`, `("bob.receive2", 159, 3)` and
`("alice.deposit", 132, 2)`, and the shape is `(12, 3, 256)` with
`header_alone()`. For `P`, the rows are `("alice.prepare", 18, 1)` and
`("alice.final", 18, 1)`, and the shape is `(9, 0, 32)`. Every pool count
and `P`'s `lg_rows` are *on paper*. The PR pins the measured values and
explains each moved pin (AGENTS.md §8).

**Tests deleted:**

- `a_finalising_exclude_refuses`. Its first case becomes Prepare's
  `prepare.prep` refusal. Its second becomes `a_statement_is_prep_or_fin`.
- `a_coin_proof_refuses`. Its cases move into `a_receive_refuses`.

**New and rewritten refusal tests.** Each names the rule it expects.
`σ_A` and `σ_P` are case states.

| test | case | lie | rule |
| --- | --- | --- | --- |
| `a_receive_refuses` | `bob.receive` (`¬f`) | `credit.address_r` flipped | `receive.address` |
| | | insert's low leaf moved onto the ID | `receive.replay` |
| | | `credit.state_is_older = false` | `receive.history` |
| | | slot 1 a dummy: `[σ_0, 0]` | `receive.coin` |
| | | slot 1 an `A` state: `[σ_0, σ(bob.genesis)]` | `receive.coin` |
| | | slot 1 another batch's `P`: `[σ_0, σ(alice.prepare2)]` | `receive.coin` |
| | | **`f` flipped against a `PREP` coin**: `finalised = true` | `receive.coin` |
| | | `prepared.prep`'s `XI` changed, children its digest | `receive.coin` |
| | | `prepared.sighting.sigil_index ^= 1` | `receive.publication` |
| | | `coin.index = 1`; the coin's value changed | `receive.membership` |
| | | `prep.N = 0`, children its digest | `receive.membership` |
| | | a coin of value `MAX_MONEY + 1` in a one-leaf pending tree, `prep.R` its root, children its digest | `receive.amount` |
| `a_finalised_receive_refuses` | `bob.receive2` (`f`) | **`f` flipped against a `FIN` coin**: `finalised = false` | `receive.coin` |
| | | slot 1 the `PREP` of the same batch: `[σ_0, σ(alice.prepare)]` | `receive.coin` |
| | | the filler broken: `prepared.sighting.published.n += 1` | `receive.publication` |
| | | **a replayed coin**: coin 0 again (`bob.receive`'s), index 0 | `receive.replay` |
| | | `coin.path` of index 0 at index 1 | `receive.membership` |
| `a_deposit_refuses` | `alice.deposit` | today's six lies, on `w.deposit` | `deposit.publication`, `deposit.coin` |
| | `alice.deposit2` | deposit coin 0 again | `receive.replay` |
| `a_ratchet_refuses` (added) | `alice.ratchet2` | slot 1 a `FIN`: `prepared.prep = fin_leaf(alice.ratchet)`, children `[0, its digest]` | `ratchet.open` |
| | | the `P` in slot 0: `[σ_P, 0]` | `ratchet.open` |
| `a_prepare_refuses` | `alice.prepare` (`¬f`) | `account.r[0] ^= 1` | `prepare.open` |
| | | **Prepare over a dummy `A`**: `[0]` | `prepare.open` |
| | | over another `A`: `[σ(bob.genesis)]` | `prepare.open` |
| | | an account whose anchor is not its ledger state: `bob.exclude`'s account and state | `prepare.prep` |
| | | **`f` flipped**: `finalised = true` with the unused leaf | `prepare.fin` |
| | `alice.final` (`f`) | **a `FIN` leaf not in the history**: `fin.N` changed | `prepare.fin` |
| | | `leaf.index = 1` (`F = 1`) with leaf 0's path | `prepare.fin` |
| | | the path of index 1 | `prepare.fin` |
| `a_statement_is_prep_or_fin` | `alice.prepare`, `alice.final` | `σ = H(prepared(f))` with kind `PREP`; `σ = fin_leaf(alice.ratchet).digest()` with kind `FIN` | (equalities, no refusal) |

**As built (S1)**, where the tests differ from the table:

- **`f` against the coin's kind** is the stronger lie: the same payload
  opened under the other kind (`finalised = true` with `fin` the `PREP`
  payload; `finalised = false` with `prepared.prep` the `FIN` payload).
  Both refuse at `receive.coin`.
- **"The path of index 1"** (`alice.final`) and **"`coin.path` of index 0
  at index 1"** (`bob.receive2`) are no lies: indices 0 and 1 share every
  level of their paths, so either path opens either leaf. They are a path
  in a history holding a second leaf, and a sibling changed at level 1.
- **`the_budgets_hold`** also pins each block's rows (§4), and
  `every_honest_step_satisfies_its_rows` asserts that the history runs
  every transition and both `f` of Receive and Prepare.
- **`a_coin_id_names_its_kind`** compares the two ID records' kind words.

Two lies from the brief are proof-level, not rows-level, and belong to S2
(§6):

- **A wrong role's proof in a slot.** Rows see only a state. A real `A`
  proof in slot 1 is refused by group 1's `System` step.
- **A dummy `P` credited, as a proof.** Rows see `σ_1 = 0`, which is
  refused above at `receive.coin`.

### 5.6 Outside the library, to keep every target compiling

- **`morps/tests/library.rs`**,
  `shielded_csv_steps_prove_and_false_ones_are_refused` (default tier).
  It moves to a one-role key over `account_rows(&p)`, at `ARITY = 2` and
  `Pads`, until S4 moves it to the family:
  - genesis is `cases[0]`;
  - "the receipt" becomes `cases[1]`, `alice.deposit` over
    `[Some(&proof), None]`;
  - the deposit's own proof is deleted;
  - the foreign-key refusal is `[Some(foreign), None]`.

  About ±12 lines. Test: `-p morps --test library`.
- **`morps-scsv/tests/history.rs`, `morps-scsv/tests/end_to_end.rs` and its `prover_memory.rs`** (slow
  tier, `test = false`). In S1 these get compile-only edits:
  - `rows` becomes `account_rows`, and `HASHES`, `LG_T` become
    `ACCOUNT_CLASS`;
  - `object::{coin, coin_stmt}` are no longer imported;
  - `a_false_coin_proof_is_refused` and
    `the_clear_key_is_found_and_proves` are deleted. The second is
    deleted for good ([`shielded-csv-family.md`](shielded-csv-family.md)
    §5.2). The first is rewritten in S2.

  They are not run in S1: the history's `P` cases need the family key.
  Its `prover_memory.rs` had uncommitted edits by another session. S1 touches
  only its `rows` call (line 67).

  **As built:** every test of `end_to_end` and `prover_memory` is
  `#[ignore = "S2: proved on the family"]`. `a_false_coin_proof_is_refused`
  is kept, its last lie ("a proof of another coin", over the deleted coin
  statement) deleted; its slot-1 lies are S2's. `the_accumulator_stays_bounded`
  names `alice.prepare` (depth 5) where it named `bob.coin`.
  `prover_memory` also needed its children taken by index (`Case` holds a
  `Vec`).

---

## 6. The worked history (S1's cases, proved in S2)

Ledger counts are `History`'s (`morps-scsv/src/testing.rs`). History starts at count 1
with the genesis block at height 0. `n_k` is the count after an append.
"dummy" is the group's dummy (`honest::dummy`).

| # | case | role, transition | slot 0 | slot 1 | witness, as it differs from today's |
| --- | --- | --- | --- | --- | --- |
| 1 | `alice.genesis` | `A` Genesis | dummy | dummy | as today, at `at(1)` |
| — | append: deposit sigil, `nf_dep` | | | | `n1 = 2` |
| 2 | `alice.deposit` | `A` ReceiveDeposit | 1 | dummy | `deposit(0)`; `Credit { alice, a_r, insert H_DEP(tag₀), state_is_older: true, history(1, n1) }` |
| 3 | `alice.send` | `A` Send | 2 | dummy | batch: coin 0 to Bob (300), **coin 1 to Bob (200)**, 14 fillers |
| — | append ×3, the first with someone's `nf` | | | | `n3 = 5` |
| 4 | `alice.exclude` | `A` Exclude, to the tip | 3 | dummy | `to: at(n3)`, newer, `history(n1, n3)`, tiles `[0, 2, 4]` |
| 5 | `alice.prepare` | `P` Prepare, `f = false` | 4 | — | `HistoryLeaf::unused()` |
| — | append `[a_nf₀]`, sigils `[someone's, alice's ξd]` | | | | `n4 = 6`; `publication = Prepared { prepared(5), xi, sighting(n4 − 1, 1), history(n3, n4) }` |
| 6 | `bob.genesis` | `A` Genesis | dummy | dummy | as today |
| 7 | `bob.receive` | `A` Receive, `f = false` | 6 | 5 | `publication`; coin 0 at index 0; `state_is_older: true`, `history(1, n4)` |
| 8 | `alice.ratchet` | `A` Ratchet | dummy | 5 | `publication`, account after 4, `a_hist.path(0)` |
| 9 | `alice.final` | `P` Prepare, `f = true` | 8 | — | `HistoryLeaf { fin_leaf(8), 0, a_hist.path(0) }`; asserts `σ = fin_leaf(8).digest()` |
| 10 | `bob.receive2` | `A` Receive, `f = true` | 7 | 9 | `fin = fin_leaf(8)`, `Prepared::vacuous(&p)`; coin 1 at index 1; `state_is_older: false`, `history(n4, n4)` |
| 11 | `bob.exclude` | `A` Exclude, to an older ledger | 10 | dummy | `to: at(n3)`, not newer, `history(n3, n4)`, tiles `[0, 2, 4]` for `b_nf` |
| 12 | `alice.deposit2` | `A` ReceiveDeposit | 8 | dummy | `deposit(1)`; `state_is_older: false`, `history(n1, n4)` |
| — | append (empty) | | | | `n5 = 7` |
| 13 | `alice.exclude2` | `A` Exclude, to the tip | 12 | dummy | `to: at(n5)`, newer, `history(n4, n5)`, tiles `[n5 − 1; 3]` for `a_nf₁` |
| 14 | `alice.prepare2` | `P` Prepare, `f = false` | 13 | — | the pending tree is empty |
| — | append `[a_nf₁]`, sigil `[alice's ξd₂]` | | | | `n6 = 8` |
| 15 | `alice.ratchet2` | `A` Ratchet | dummy | 14 | `a_hist.path(1)`; asserts `HISTORY_N = 2` and the root |
| 16 | `bob.exclude2` | `A` Exclude, to the tip | 10 | dummy | `to: at(n6)`, newer, `history(n4, n6)`, tiles `[n6 − 1; 3]` for `b_nf` |
| 17 | `bob.send` | `A` Send | 16 | dummy | batch: coin 0 to Alice (100), 15 fillers; an empty pending tree |
| 18 | `bob.prepare` | `P` Prepare, `f = false` | 17 | — | the anchor is the ledger state after 16 |

This is the family doc's §5.2 table, in an order whose ledger heights
work. Every transition is proved at least once:

| transition | cases |
| --- | --- |
| Genesis | 1, 6 |
| Exclude | 4, 13, 16 (to newer); 11 (to older) |
| Send | 3, 17 |
| Ratchet | 8, 15 |
| Receive, `f = false` | 7 |
| Receive, `f = true` | 10 |
| ReceiveDeposit | 2 (payee older); 12 (payee newer) |
| Prepare, `f = false` | 5, 14, 18 |
| Prepare, `f = true` | 9 |

Cases 7 and 8 are two consumers of one `P`. Cases 10 and 11 are "two
receives in a row", then an exclude. The merge of unequal depths is case
7: `bob.genesis` at depth 1 and `alice.prepare` at depth 5. Case 10's
prefix of a ledger by itself relies on `prefix` being reflexive
([`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) §4.9).

**S2 over it.** `morps-scsv/tests/history.rs` becomes the family
fixture:

- `RoleSpec::<2, Clear>::new(vec![(A, 1), (P, 1)], search, account_rows(&p), LABEL)`
  and `RoleSpec::<1, Pads>::new(vec![(A, 1)], search, prepare_rows(&p), LABEL)`,
  as `morps-snark/tests/fixed_point.rs`'s `ap_roles` with applications;
- `cache::keygen_family` and `ProverSetup::of_family` for each role;
- each case proved by its role's setup over its children's files
  (`prove_step_files`).

`morps-scsv/tests/end_to_end.rs` keeps the family doc §5.2 list:

- **Verification:** every proof verified natively, by its role's verifier
  setup, and by the decider over the directory.
- **Tamper sweeps:** on `bob.receive` and `alice.prepare`.
- **Accumulator bounds:** each role's accumulator held bounded.
- **The slot-1 lies of `bob.receive`'s step**, each refused by the native
  verifier, the setup and the decider (`forged_child`, `forged_step`):
  - an unproved `P`, flag on and flag off;
  - a corrupted `P`;
  - a dummy;
  - `alice.prepare2`'s proof (another batch);
  - `alice.final`'s proof (a `fin` where a `prep` is opened);
  - **an `A` proof** (`alice.exclude`'s), the wrong role.
- **Prepare's lie:** Prepare over a forged `A` child.
- **`a_false_account_proof_is_refused`:** as today.

Its `prover_memory.rs` holds `bob.receive` and `alice.prepare` (since P5
the synthetic family's, [`shielded-csv-family.md`](shielded-csv-family.md) §5.6).

**As built (S2)**, where the code differs from the list above:

- **The fixture** is `history::roles(&p, search_a, search_p)`, the two
  `RoleSpec`s above, through `cache::keygen_family` with `find_family`;
  the directory is written and read back, both prover setups and both
  verifier setups are built from it, and each role's validating setup
  records its role. Every case is proved by `prove_step_files` over its
  children's files, `None` for a dummy (the setup's zero-transcript
  dummy, `honest::dummy`). The fifteen proofs are 95,704 B (`A`) and
  81,672 B (`P`) each, every `A` with accumulator `(6, 10)` and every `P`
  `(5, 11)`.
- **The decider** is one over nothing but the directory on disk
  (`Dir::read`, `admit_dir`); it decides every proof at its role and
  refuses it at the other.
- **The slot-1 lies** are refused twice: by the setup's judge over the
  files (`prove_step_files`; a wrong role's file by its parse), and,
  proved regardless (`forged_step`), by the native verifier, `A`'s verifier
  setup and the decider, each at the opening. The lies: an unproved `P`,
  flag on and off; a corrupted `P`; the group's dummy (taken from
  `alice.send`'s workload); `alice.prepare2`'s `P` (another batch); a
  `FIN` presented as `PREP` (`alice.final` in `bob.receive`) and a `PREP`
  as `FIN` (`alice.prepare` in `bob.receive2`). **An `A` in the `P` slot**
  cannot be proved at all: the parent's workload does not place a child
  whose transcript class is another role's (`the children's openings read
  back: class 4 holds 279 hashes, the layout 248`), so only the file
  path's refusal is a verdict.
- **Prepare's lie** is `a_false_prepared_account_is_refused`: `P` over an
  unproved `A` claiming `alice.exclude`'s state.
- **Pinned** in `the_family_is_found_and_its_census_is_pinned`: each
  role's `Declared` and the census line of `bob.receive` and
  `alice.prepare`. `the_rate_sweep` (ignored) prints the family's sizes at
  `ρ_P ∈ {1/64, 1/256, 1/1024}`.
- **Found in the generic layer** (fixed, D355): a level's SC file was looked
  up by its `V`'s digest alone, and `A`'s group 0 and `P` share `V` (both
  verify `A` children) but not `R`; `P`'s setup read `A`'s file. It now
  takes the file holding both declared digests (`cache::objects_of`).

---

## 7. Implementation order and effort

Each step compiles and passes its one targeted test. Iterate with
`--profile check-release`. Line counts are Rust, net, *estimates*.

| step | edit | src | tests | the test that proves it |
| --- | --- | --- | --- | --- |
| E1 | Extract with no behaviour change: `prep_payload` from `exclude` (which calls it); `coin_in` from `coin_statement` (which calls it, then hashes body and statement); `deposit` from `deposit_coin` (which calls it, then `coin_statement`) | +8 | 0 | `-p morps-scsv --lib the_budgets_hold` (every pin unchanged) |
| E2 | `statement`, `HistoryLeaf`, `Prepare`, `prepare`, `PREPARE_CLASS`, `prepare_rows`, `prepare_step`, `step!` by arity. `Case` by slice and `Role`. Two `P` cases added to today's history: `alice.prepare` over `alice.exclude` and `alice.final` over `alice.ratchet`; `every_honest_step_satisfies_its_rows` counts 17 until E5 | +75 | +45 | `-p morps-scsv --lib prepare` (`a_prepare_refuses`, `a_statement_is_prep_or_fin`) |
| E3 | `open_prepared(f, …)` on `statement` and slot 1; Ratchet's call; the history's ratchets, and its coin proofs until E5 deletes them, read slot 1 | +4 | +6 | `-p morps-scsv --lib ratchet` |
| E4 | Exclude without its finalise branch or its coins opening. History's finalising excludes become an exclude plus a Prepare. The `PREP` consumers (Ratchet, CoinProof) take the `P` state | −24 | −15 | `-p morps-scsv --lib exclude` |
| E5 | `Credit`, `credit`, `Receive` with `f`, `Prepared::vacuous`, `ReceiveDeposit`, `receive_deposit`; `CoinProof`, `coin_proof`, `coin_statement`'s body, `deposit_coin` deleted; `account_rows`, `ACCOUNT_CLASS`, `index`; `object` retirements; `history()` as §6; tests as §5.5 | +60 | +10 | `-p morps-scsv --lib` (every lib test, once) |
| E6 | §5.6: `morps/tests/library.rs` on `account_rows`; compile-only edits of the slow tier | −2 | −60 | `-p morps --test library` |
| *S2*, after G1 | §6: the family fixture, `end_to_end`, `prover_memory`; the `S₂` key path deleted | −20 | +200 | `-p morps-scsv --test end_to_end` (slow tier, named) |

Total S1 (E1–E6): about **+120 src** and **−15 tests** (*estimate*;
+60 written, −75 deleted), with no format change.

**Before G1** (no proof needed): all of E1–E6. They change rows,
witnesses and the rows evaluator only, and `rows_hold` needs no key.
E6's library test proves `A`'s application at one group, which works
today (`HashLayout::with_application` refuses only beside a second
group, [`shielded-csv-family.md`](shielded-csv-family.md) §2.1).

**After G1** (and F5/F6, built at `HEAD`): S2 onward. The family keygen
with an application on `A` at two groups needs G1. Reading slot 1's state
in group 1 is G1's per-group `App.ChildState` tile.

---

## 8. Open points and not checked

**Where the code contradicted [`shielded-csv-family.md`](shielded-csv-family.md)** (points 1–3 corrected there at S1):

1. §1.1 said "the XI opening and `gadget::publication` (59 hashes) are
   gated by `¬f` (`when_equal`); at `f = true` their slots are free". The
   `Cs` can gate an equality, not the publication's internal `eq`,
   `all_zero` and carry checks (`morps-snark/src/recursion/app/gadget.rs`, `morps-scsv/src/gadget.rs`, *read*).
   This design gates the two cells that tie the block to the coin, and
   fills the block at `f = true` with `Prepared::vacuous` (§2.4). The hash
   count is unchanged. The rows hold at `f = true` only for a filler that
   satisfies them, so the wallet must build one.
2. §5.1 said "`index` lists `A`'s seven". `A` has six transitions; `P`'s
   one makes seven in all.
3. §1.2 said the `P` class needs "18 hashes, a pool slot and the two
   slots `Alloc` reserves". `Alloc::new` reserves one slot, the
   selector's (`hashes − 1`). The pool starts at `hashes − 2`. So it is
   18 + 1 + 1 = 20 of 32. The class is 32 either way.
4. §5.1 estimated +80 src lines for the crate. This design counts about
   +120 for `morps-scsv/src/transition.rs` alone (§1).

**Elsewhere:**

- [`wallet-integration.md`](wallet-integration.md) §3 says sending is "a
  batch of 64 here". `morps-scsv/src/lib.rs` has
  `COINS = 1 << (2 * BATCH_HEIGHT) = 16`.

**Settled by S1** (each by a test at the rows):

- Every hash, pool-slot and row count of §3 and §4 is measured (§4),
  ReceiveDeposit's two slots included. The SC file sizes are not.
- `Prepared::vacuous` satisfies `publication`: `bob.receive2` holds at
  its rows.
- `prefix` accepts a ledger as a prefix of itself: `bob.receive2`'s
  `history(n4, n4)`.
- Reading `s` before the muxes compiles as written, the reads bound to
  locals.
- `credit` runs last: the history takes each receive's new account from
  `Filled::last` (`account_of`), and the next step opens it.

**Not checked:**

- G1's actual API.
- Whether `ProverSetup::step_holds` at a role reads group 1's child state
  in `ChildState(i + 2^8)`, as `rows_hold` does from the slice.
- Lean: untouched, and stale at every relation here.

**What the `shielded_csv` wallet checkout must change** (from
[`shielded-csv-family.md`](shielded-csv-family.md) §5.4,
[`wallet-integration.md`](wallet-integration.md) §4 and
[`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) §5.2;
the checkout is not visible here):

- **Proof types.** Two proof types, `Account<P>` and `Prepared<P>`. Its
  `Coin<P>` stops being a proven statement and becomes the coin bundle.
  The coin-proof relation goes.
- **Receive.** The wallet's receive takes the bundle and, at `f = false`,
  the publication witness it fetches. It builds the `Receive` witness of
  §3.5:
  - `finalised` comes from the bundle's statement kind;
  - `prepared` is the fetched publication, or `Prepared::vacuous(p)` at
    `f = true`;
  - `coin` is the bundle's leaf, index and path.
- **Prepare.** `prepare_sigil` becomes Prepare.
  - At `f = false` it needs the account only.
  - At `f = true` it needs a `HistoryLeaf`. So the wallet keeps, from
    each Ratchet, its `FIN` payload (`Filled::of(fin::KIND)`) and its
    history tree, to produce the path later.
- **Order of a payment:**
  1. exclude to the tip;
  2. prove `P`;
  3. sign and publish the sigil;
  4. hand over coins;
  5. ratchet (Ratchet's slot 0 a dummy, slot 1 the `P`).

  After proving `P`, the next step is Ratchet, and receives wait for it
  (open decision 6, a wallet rule).
- **The finalising Exclude and its `finalise` bit go.**
- **Deposits** are received by `receive_deposit_step` from the deposit's
  `Sighting` and the block's deposit tree. There is no `DepositCoin`
  proof.
- **Children by role.** `A` steps take two states, `P` steps one.
