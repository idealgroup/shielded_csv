# Shielded CSV on the family `{A, P}`

> **Before the MAC change.** This document describes the relations before
> MAC-authenticated sigils. The account's layout, the seventh transition
> (Disprove), the `next` check and the published leaf are in
> [`shielded-csv-sigil-mac.md`](shielded-csv-sigil-mac.md), which is the
> current design where the two differ.

**Status:** proposal (2026-11-28); step G1, an application at two groups,
built (D351, §2.5), step S1 built (D353) and step S2 built (D355, §5.5,
§8), the rest not. Stage 4 of
[`multi-proof-architecture.md`](multi-proof-architecture.md) §8: Shielded
CSV's transitions on the clear account artifact `A` and the padded prepare
artifact `P`, and the generic change that lets `A` carry an application
beside a second group. It builds on stage 3
([`family-setup.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-setup.md): F1–F4 built, F5–F7 not) and assumes
F5 (family finder and keygen, `RoleSpec::app`) and F6 (the `{A, P}` chain
and its measurement) land first. Statements marked *read* are from the code
at `fbaf90c5f` (committed versions of the files another session is
editing); *reasoned* ones are arguments not run. Numbers are *measured*
(with where), *modelled* or *on paper*. Step G1 is built, its
measurements §2.5's; step S1, the relations by role at the rows, is built
(D353, as designed in [`shielded-csv-relations.md`](shielded-csv-relations.md));
step S2, the family keygen with both applications and the worked history
proved, is built (D355), its measurements §8's; nothing else here is built.

---

## 0. In brief

- **Six transitions in `A`, one in `P`, none on its own.** `A`: Genesis,
  Exclude, Send, Ratchet, Receive, ReceiveDeposit (six of eight stacked
  slots, `lg_t = 3`, as today). Receive is one transition whose bit `f`,
  the kind of the coin's `P`, selects whether publication is checked
  (owner, 2026-11-28). `P`: Prepare, one
  transition with two branches selected by the finalised bit `f`.
  `CoinProof` and the standalone `DepositCoin` are deleted. Their checks
  move into the receiving `A` step, and the finalising branch of `Exclude`
  moves into `P` (§1).
- **Hash budgets** (*on paper*, from the gadgets' counts in
  `morps-scsv/src/transition.rs`): the largest `A` transition is Receive
  of a coin whose sender has not ratcheted, at 159 against a class of 256.
  Prepare is 18 hashes, so `P`'s class is 32 (§1.2).
- **The coin** is the coin file (D363): `P`'s proof file, its statement's
  preimages, the coin leaf, its index and its path in `R`, with a version,
  the kind and the family key: `P`'s proof file plus 1,070 B (`f = true`)
  or 1,198 B (`f = false`). The publication witness (7,472 B) is fetched by
  the receiver from the ledger, not sent (§1.4).
- **An application at two groups needs no format change** (built, G1,
  §2.5). The
  application stays one group's, group 0's, as
  [`stacked-groups.md`](https://github.com/idealgroup/MORPS/blob/main/docs/stacked-groups.md) §10 agreed. Its class sits in
  group 0's window and its rows in group 0's high half. The one new thing
  is one `App.ChildState` tile a group, concatenated in slot order into
  `R`'s child-state block (§2). `MORPSA20`, `MORPSC20`, `MORPSF01` and
  `MORPSK18` are unchanged: the level part already records one application
  an artifact. About +130 lines of generic Rust (*estimate*).
- **The class is per artifact already.** `A` records 256 and `P` 32 in
  their own level parts. Measured, a child of class 256 costs its parent
  nothing: 1,538 permutations to verify at either class (§3).
- **Dummies.** `P` never holds one: Prepare opens its child as an account.
  `A`'s slot 1 holds a dummy at every step but Receive and
  Ratchet, and its slot 0 at Genesis and Ratchet. A dummy `P` cannot be
  credited, because every transition that reads slot 1 opens it as a hash
  output and a dummy's state is zero (§4).
- **The single key is not deployed.** The Shielded CSV `S₂` key path
  (`morps_scsv::rows` with seven transitions) is replaced; the same seven
  transitions under one `S₂`-shaped key are `morps-scsv-s2`, a cost
  benchmark (D357, D370, §5.3).
- **Sizes** (*measured*, S2, §8): `P`'s proof with its application is
  81,672 B at rate 1/64, `P` without one plus 752 B (the stage-4
  criterion, within 1.5 KB, is met); `A`'s is 95,704 B. A proof file is
  the proof plus its header: 82,146 B at `P`, 96,226 B at `A` (the
  header holds the window, D371). The coin
  file is `P`'s proof file plus 1,070 B or 1,198 B (D363), against the
  94,024 B proof of the single key it replaces (D360).
- **Build plan:** seven gated steps. The generic step and the relations
  step can proceed in parallel. About +340 src and +410 test lines of
  Rust, net (*estimate*). No format change at any step (§9).

---

## 1. The relations

### 1.1 Transitions

Today's transitions are the seven of `morps_scsv::index`
(`morps-scsv/src/lib.rs`), enumerated by `morps_scsv::rows`. Their hash
counts are asserted by `the_budgets_hold` (`morps-scsv/src/tests.rs`,
*measured*). The new counts are *on paper*: today's gadgets' counts
(`shielded-csv.md` §4.5, §9) recombined, nothing run. Slots are `A`'s
`(slot 0: an A, slot 1: a P)` and `P`'s `(slot 0: an A)`. "dummy" means
that slot's group's dummy (`honest::dummy`, D349): the zero transcript
of D332 ([`recursion.md`](https://github.com/idealgroup/MORPS/blob/main/docs/recursion.md) §8), a zero witness whose hash
constants the flag scales, so no sponge runs and nothing is hashed for it.

| today (hashes, measured) | in the family | artifact | slot 0 | slot 1 | opens | hashes (on paper) | class |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Genesis (5) | Genesis | `A` | dummy | dummy | nothing | 5 | 256 |
| Exclude, `f` clear (124) | Exclude | `A` | `A` | dummy | `σ_0` as `ACCOUNT` | 136 | 256 |
| Exclude, `f` set (124) | Exclude to `ℓ = newer`, then Prepare | `A`, then `P` | — | — | — | 136, then 18 | — |
| Send (33) | Send | `A` | `A` | dummy | `σ_0` as `ACCOUNT` | 33 | 256 |
| Ratchet (93) | Ratchet | `A` | dummy | the account's own `P`, `f = false` | `σ_1` as `PREP` | 93 | 256 |
| CoinProof (70) + Receive (93), before or after the sender's ratchet | Receive | `A` | `A` | a coin's `P`, `f` either | `σ_0` as `ACCOUNT`, `σ_1` as `PREP` or `FIN` by `f` | 159 | 256 |
| DepositCoin (43) + Receive | ReceiveDeposit | `A` | `A` | dummy | `σ_0` as `ACCOUNT` | 132 | 256 |
| — (the finalising branch of Exclude) | Prepare | `P` | `A` | — | `σ_0` as `ACCOUNT` | 18 | 32 |

How the counts are made (each term a gadget of `morps-scsv/src/gadget.rs`
or a hash of `morps-scsv/src/transition.rs`):

- **Exclude:** 3 opens (`cm`, keys, ledger), 32 for the prefix, 99 for
  three tiles (33 each: a block leaf, its `D_L = 16` path, a gap leaf and
  its `D_W = 15` path, D364) and 2 new (the ledger record and `cm′`), as
  [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) §4.11's
  table without its last row, at 28 a tile there. The coins record is carried as a digest.
  Today's code opens it for the prepared statement (`open_records`).
- **Receive:** 4 opens (`cm` and its three records), then 2 for `PREP`
  and `XI`, 58 for `gadget::publication`, and 8 for the coin: leaf, a
  `D_P = 6` path and `H_SEND`. Then today's Receive work: 1 for the
  address, 51 for the insert, 32 for the history prefix, 3 new. That is
  [`multi-proof-architecture.md`](multi-proof-architecture.md) §2.3's 159.
- **Receive, one transition for both kinds**, at the larger kind's count
  and no more: 159, the `f = false` count above.
  - `σ_1` is opened by one hash whose payload and kind word are selected
    by `f` (`set_when`, as Prepare's output hash): the `PREP` payload
    `(ξd, R, N)` or the `FIN` payload `(R, ℓ_pub.root, N, ℓ_pub.N)`, one
    block each. No second opening.
  - The `XI` opening and `gadget::publication` (59 hashes) always run:
    the rows gate an equality, not a gadget's internal checks. Two cells
    tie the block to the coin, and only they are gated by `¬f`: the sigil
    digest in `σ_1`'s payload and `ℓ_pub`, which is the `FIN` payload's
    at `f`. At `f = true` the step builder fills the block with
    `Prepared::vacuous`, a constant publication that satisfies it
    ([`shielded-csv-relations.md`](shielded-csv-relations.md) §2.4).
  - Everything after is shared. A finalised coin uses 100 of the 159.
  - Rows: Receive's, plus the selection rows of one payload and of
    `ℓ_pub` (a few dozen, *modelled*).
- **ReceiveDeposit:** 4 opens, DepositCoin's 33 (`nf_dep` 1, the deposit
  account through `found` 5, `ξd` 1, `gadget::published` 26), 8 for the
  coin, 1 for the address, 51 for the insert, 32 for the prefix and 3 new:
  132. The architecture doc's 134 also counts the coin body and the
  statement, which no longer exist.
- **Pool slots** are on top of the hashes and are not recounted:
  Exclude's are 3 today (*measured*). Every `A` transition leaves more
  than 90 slots of 256 free.

**Why Receive is one transition and ReceiveDeposit another.** The two
kinds of a sent coin share every check but publication, so one transition
carries Receive's rows and a payload selection, about 3,060 rows, under
the `2^{12}` of `A`'s row box. ReceiveDeposit reads no slot 1 and has
DepositCoin's rows in place of the slot-1 rows. Folding it in as well is
about 1,891 + 1,170 + 563 ≈ 3,620 rows and a second selection in one
block (*modelled*): under the 4,095 a block holds, by a margin the model
does not guarantee. A block past 4,095 would double every slot's row box.
It is kept apart because it saves nothing: the class and `lg_t = 3` are
the same either way.

**Rows** (*modelled* from [`shielded-csv-implementation.md`](shielded-csv-implementation.md)
§5's per-transition rows): Receive about 1,891 + 1,170 ≈ 3,060,
ReceiveDeposit about 1,891 + 563 ≈ 2,450, and Exclude about 3,566 less the
finalising rows. The longest block stays Exclude, so `lg_rows = 12` and
`lg_t = 3` hold for `A` as today. A count over 4,095 would double `A`'s
row box. Step S1 asserts the count before any proof (§9).

### 1.2 `P`'s one transition: Prepare

**Child 0:** the account's latest `A` proof. **Witness:** the account
`(keys, ledger, coins, r)`, the bit `f`, and for `f = true` a history
index `j`, the finalisation leaf's payload and its path.

1. **Open** (`prepare.open`): `σ_0` as `ACCOUNT` (`child_is(0, ·)`), and
   its keys, ledger and coins records. 4 hashes.
2. **Not finalised** (`prepare.prep`), its rows gated by `¬f`
   (`when_equal`):
   - `anchor = ledger_state`, both the ledger record's;
   - `ξd = H_XI(nf_cur ‖ cm ‖ anchor)`, 1 hash, `cm` being `σ_0` itself;
   - the output payload is `prep = (ξd, R, N)`, with `(R, N)` the coins
     record's pending tree.
3. **Finalised** (`prepare.fin`), gated by `f`: the output payload is a
   `FIN` payload `(R′, ℓ_pub.root, N′, ℓ_pub.N)` from the witness. The
   output's digest is a leaf at index `j < F` of the history tree
   `(history.root, F)`: `gadget::path` over `D_H = 12` levels, its root
   equal to the record's under `f`. 12 hashes, one pool comparison.
4. **Output** (`prepare.output`): one hash whose payload is the selected
   one (`set_when`, as `exclude.finalise` selects today). Its kind word is
   `PREP` or `FIN`, so `f` is the kind of `σ_P`. 1 hash.

Every run pays both branches: 4 + 1 + 12 + 1 = **18 hashes**, *on paper*
(the architecture doc's "about 25" was a model). With one transition,
`lg_t = 0`, and with no selector header the class needs 18 hashes, a pool
slot and the one slot `Alloc` reserves, the selector's
(`morps-snark/src/recursion/app/cs.rs`, `Alloc::new`): 20. So `P`'s class
is **32**.

**What Prepare moves.** Today the finalising Exclude forms `ξd` over the
new `cm′` it seals (`exclude.finalise`). Here `ξd` is over `cm = σ_0`: the
sealing hashes stay in `A`'s Exclude, and Ratchet opens the account under
`ξd.cm` as it does today (`ratchet.state`). Any run of Exclude with
`ℓ = newer` leaves `anchor = ledger_state`, so an account that ran one is
ready to prepare.

`f = true` may name any past finalisation `j < F`, so one ratcheted
account can hand out a `fin` for any of its past batches.

### 1.3 Public statements

The public item stays `key ‖ σ`, 64 bytes (`transcript::public_bytes(0)`), `key` the
family key ([`family-key.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-key.md) §3).

| proof | `σ` | kind word (`object::KIND_WORD`) |
| --- | --- | --- |
| `A` | `cm = H_ACCOUNT(keys ‖ ledger ‖ coins ‖ r)` | `ACCOUNT` `0x05` |
| `P`, `f = false` | `prep = H_PREP(ξd ‖ R ‖ N)` | `PREP` `0x14` |
| `P`, `f = true` | `fin = H_FIN(R ‖ ℓ_pub.root ‖ N ‖ ℓ_pub.N)` | `FIN` `0x17` |

Roles already keep an `A` out of a `P` slot ([`family-key.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-key.md)
§3.3, F8). The kinds keep `prep` and `fin` apart within `P`'s slot, so `FIN`
becomes a kind needed for soundness ([`shielded-csv.md`](shielded-csv.md)
§1.3's table). `COIN_STMT` (`0x0D`) and `COIN` (`0x18`) lose their only
producers. They are retired and their numbers are not reused.

### 1.4 The coin bundle and what the receiver checks

**On the wire** (sender to receiver), the coin file
(`morps-scsv/src/coin.rs`, D363; *measured* by `a_coin_file_is_its_bytes`;
its layout in [`shielded-csv.md`](shielded-csv.md) §8.1):

| part | `f = false` | `f = true` |
| --- | --- | --- |
| `P`'s proof file (the proof and its 458 B header) | `B_P` | `B_P` |
| the version and the kind | 2 B | 2 B |
| the family key | 32 B | 32 B |
| the proof file's length | 4 B | 4 B |
| `σ_P`'s preimage(s) | the `PREP` payload and the `XI` payload, 256 B | the `FIN` payload, 128 B |
| the coin's `OUT_COIN` leaf | 128 B | 128 B |
| its index `i` | 8 B | 8 B |
| its path in `R` (`D_P = 6`) | 768 B | 768 B |
| **beyond `P`'s proof file** | **1,198 B** | **1,070 B** |

The receiver fetches the publication witness from the vRPC when
`f = false`. That is a `gadget::Sighting` (the sigil leaf, its index and
`D_S` path, the block leaf, `ℓ_pub` and the newest path: 3,376 B) and a
`PrefixPath` from `ξd`'s anchor to `ℓ_pub` (4,096 B), 7,472 B in all. The
sender need not come back.

**Before proving**, the wallet checks the bundle (D281: the prover does
not decide a child). The bundle is the coin file `morps_scsv::coin::Coin`
(D363), which also carries a version, the kind and the family key: 1,198 B
beyond `P`'s proof file at `f = false`, 1,070 B at `f = true`
([`shielded-csv.md`](shielded-csv.md) §8.1). `Coin::check`, cheapest
first, each refusal a named `CoinError`:

1. the family key is the verifier's (`Family`), and its parameters a
   network's (`Network`), whose window `B` the next steps use;
2. each payload's kind word is its field's, `OUT_COIN`, `PREP` and `XI`,
   or `FIN` (`KindWord`), and a `PREP`'s `XI` is the `XI` payload's
   digest (`Xi`);
3. `i < N` of the statement's `(R, N)` (`Index`), and the path opens the
   leaf at `i` to `R` (`Path`; `tree::root_of`);
4. the leaf's recipient is `H_ADDRESS(id ‖ r_addr)` of the receiver's
   account (`Recipient`);
5. at `f = false`, the fetched publication: its sigil names `ξd`, opens
   in its block, the block is the newest of `ℓ_pub`, and
   `ℓ_t.N < ℓ_pub.N ≤ ℓ_t.N + B` (`Publication`); its prefix path is left
   to the Receive step. At `f = true` no publication is taken;
6. `π_P` verifies at `P` and `σ_P`, the digest of the given payload
   (`morps::Verifier::verify`; `Proof`), so under the verifier's `B`: a
   coin proved under another window is `Proof(Error::Header)` (D371).

It returns a `Checked` coin, whose `receive(credit)` is the Receive
witness (`Prepared::vacuous` at `f = true`). The file is a loader type,
not prover or verifier code (AGENTS.md §6).

**What the receiver's `A` step proves** about the coin:

| check | Receive, `f = false` | Receive, `f = true` |
| --- | --- | --- |
| slot 1 is a proof of `P` that verifies, flag on | the `System` and `Query` steps of group 1 | the same |
| `σ_1` opens as | `PREP`, then its `ξd` as `XI` | `FIN` |
| publication | `gadget::publication` on `ξd` with its anchor `ℓ_t`: `ξd` is a sigil of a block on `ℓ_t`'s chain within `B` after it, giving `ℓ_pub` | none in this step: the `FIN` leaf carries `ℓ_pub`, and Ratchet checked publication when it appended the leaf (§7, invariant H) |
| membership | `path(outLeaf, i) = R`, `i < N`, `(R, N)` the statement's | the same |
| the coin ID | `H_SEND(tag)` | `H_SEND(tag)` |
| the payee | `recipient = H_ADDRESS(id ‖ r_addr)` with `id` the account's | the same |
| replay | the insert of the ID into the received set | the same |
| the ledger | `prefix(older, newer)` of `ledger_state` and `ℓ_pub` | the same |
| the amount | `balance′ = balance + value ≤ MAX_MONEY` | the same |

ReceiveDeposit has DepositCoin's account and `gadget::published` checks
in place of the slot-1 rows, `H_DEP(tag)` as the ID, and slot 1 a dummy.

---

## 2. Application rows at two groups

### 2.1 What refuses today (*read*)

| site | refusal |
| --- | --- |
| `HashLayout::with_application` (`morps-iop/src/keccak/region/layout.rs`) | "an application beside a second group", and it reads `self.one()`, the one group's walk |
| `HashLayout::stacked` (same file) | a part with `app_hashes() > 0` |
| `sc::Stack::of` (`morps-snark/src/recursion/sc.rs`) | "an application beside a second group" |
| `sc::prove`, the views (same file) | an application's rows built from `shape0` and passed to `hadamard::Prover::halves` with `had.pop()`, one group's |

Already group-0-shaped and kept as they are: `setup::first_sc` ("the
System step's first group's consumer: the one an application's rows are
in"), `step_holds`, `proves` (group 0's views), `rows_are_s` (every
group's own application shape), `RegionStatement::application` (the one
group with an application), and `case::workload_in`, which writes the
step's payloads at region `APPLICATION`, group 0's input class.

### 2.2 The rule

**G8. The application is group 0's.**

- Its class is in group 0's window, placed first fit in group 0's gaps
  (`sponge::layout`, as today).
- Its `App.Preimages` and `App.Digests` tiles are group 0's.
- There is **one `App.ChildState` tile a group**, each over that group's
  transcript class and child axis, at its framing's state slots
  (`HashLayout::child_state`). This keeps G2, "no tile crosses a group".
- Its rows are the high half of group 0's rows. The stack's row index is
  group 0's, so every other group's rows fit the low half.
- In `R`, its column blocks are group 0's application half. The
  child-state block has `lg_child = lg_tile + γ` element bits: the groups'
  tiles in slot order, which is group order (`HashLayout::slots`).
  `Stack::of` already requires equal arities.

At one group every item is today's, so no pin moves.

**Why group 0, not a stack-wide half.** A stack-wide high half would need
the application's entries in every group's `R_g`, since the stacked `R` is
$$ R(x, y \Vert y_g) = \sum_g \mathrm{eq}(y_g, g)\, R_g(x, y) $$
([`stacked-groups.md`](https://github.com/idealgroup/MORPS/blob/main/docs/stacked-groups.md) §13), or a new column block
outside the group coordinate. The first doubles the 0.65 MB of rows in the
SC file. The second is a new `RestShape` layout. Group 0 is where the
setup, the statement and the workload already look.

### 2.3 What changes, by site

| crate, site | change | Rust lines (*estimate*) |
| --- | --- | --- |
| `morps-iop` `HashLayout::with_application` | unchanged, applied to group 0's part before stacking (call sites below) | 0 |
| `morps-iop` `HashLayout::stacked` | admits an application in part 0 only; for each part `g ≥ 1` it adds that part's `App.ChildState` tile (its `child_state()` and child axis), shifted with the part; `AppReads::child_state` becomes one tile id a group (it loses `Copy`) | +35 |
| `morps-snark` `consumer::Sc::of`, `ScTiles::app` | group 0's application blocks from every group's child-state tile; the claim list holds `2 + G` application tiles | +15 |
| `morps-snark` `sc::Stack::of` | the refusal becomes "an application on a group other than the first", plus "the stack's row index is group 0's": `ν = ν_0`, with group 0's application base past every group's rows | +10 |
| `morps-snark` `sc::short_value` | the child-state term is $$ \sum_g \mathrm{eq}(s_\gamma, g)\, t_{\mathrm{child},g} $$, one verifier multiplication at `G = 2` | +10 |
| `morps-snark` `sc::prove` / `check` | the application's views taken once from group 0 (today's `app_views`), the landing sending `2 + G` application tile values | +15 |
| `morps-sumcheck` `hadamard::Prover` | `stacked` takes an optional high half for group 0's children, weighted by group 0's `eq(τ_g, 0)`. `halves` becomes `stacked` at one group with a high half, not a second constructor | +30, −20 |
| `morps-snark` `lower` | `2 + G` application tile claims through the selector pipeline, as every tile | +5 |
| `morps-snark` `finder::step`, `case::with_case_of`, `finder::candidate` | `parts[0] = parts[0].with_application(h)?` before `HashLayout::stacked`. `deployed_sc_over`/`sc_consumer` pass the application to group 0 and `AppRows::default()` to the others. `candidate` takes an application (today "with no application") | +15 |
| `morps-snark` `honest::dummy` | none: a dummy is a child, and the application is the parent's (*read*: `ClassRegion::per_child`) | 0 |
| `morps-snark` `recursion::app` (`Builder`, `cs`, `transition_holds`, `rows_at`) | none: a class an artifact (`Builder::new(hashes)`), children a slice in slot order (`Fill::new(class, w, children, params, index)`, `Atom::ChildState(i + 2^8·child)`) | 0 |
| `morps-artifact` level part | none: `Application { lg_rows, lg_t, hashes }` is one record a level ([`verifier-artifact-format.md`](https://github.com/idealgroup/MORPS/blob/main/docs/verifier-artifact-format.md) §10.5), and the group carrying it is a rule (G8), not a field | 0 |
| `python/morpsa` | none beyond F7's two-group support: it runs the tape and derives no tile (*read*: no `ChildState` there) | 0 |

**Format: no change, no new magic.** What moves is in the tape (more
application tile claims, one more landing element a group), and the tape
is data under the existing magics. The prover key holds the same objects
(`MORPSK18`). The manifest is untouched (`MORPSF01`).

**Prover cost** (AGENTS.md §8, counted before building, *modelled*):
`G − 1` more tile claims in the selector pipeline (a few dozen `Aux` cells
and blocks each, on the stage-1 table's scale) and one landing element a
group. The application's views are built once, as today. The Hadamard run
keeps its tables, with group 0's high half beside the stacked low half.

### 2.4 Soundness obligations of G8

| what | must hold | why (*reasoned*) |
| --- | --- | --- |
| a state the application reads is the state a group verified | `App.ChildState`'s bits at slot `k` are the absorbed state of the child that group `g(k)`'s `System` step ties to its `P` cells | the tile reads the same instances of group `g`'s transcript class that group `g`'s `SC.Messages` reads, so both are claims on `D`; the tile is per group (G2), and slot order is group order (`HashLayout::slots`) |
| slots cannot be swapped | the `R` block's child coordinate `k` is group `k`'s tile at arity 1 | `short_value`'s sum is over `eq(s_γ, g)`; a test feeds swapped states and is refused (§9, G1) |
| the zerocheck covers the application's rows | a false selected row of the application fails except with small probability | its rows are group 0's high half, under the weight `eq(τ_g, 0)·eq(τ_j, ·)` of the stacked run; [`stacked-groups.md`](https://github.com/idealgroup/MORPS/blob/main/docs/stacked-groups.md) §9's error $$ (\nu + \kappa + \gamma)/\lvert F \rvert $$ |
| a dummy in any group cannot be opened | `v_c = 0 ⇒ σ_c = 0` in every group | each group's flag rows are in its own system rows (built, F4); with the first row above, the application reads that zero |

### 2.5 As built (G1, D351)

**Where it lives.** `HashLayout::stacked` takes an application on its
first part, added there by `HashLayout::with_application` before the
stack (`finder::step`, `cache::layout_of`), and gives each later part its
own `App.ChildState` tile from its framing alone
(`HashLayout::child_state_spec`): each group's `Reads::app` is a
`GroupApp`, group 0's the application's tiles with its own
`App.ChildState`, a later group's its own `App.ChildState`, and
`ScStep::app_tiles` lists them in group order. `consumer::Sc::of`
applies G8 once: group `g ≥ 1`'s consumer has no application, so the finder, the case and the setups pass the application
as at one group. `sc::Stack::of` refuses an application past group 0 and
a group whose rows reach group 0's application base.
`hadamard::Prover::stacked(n, groups, hi)` takes group 0's high half;
`Prover::halves` is gone. `StackedMats::of` and `cart::split_in` carry
group 0's bit-form rows into and out of the stacked SC file.
`Live::stacked` keeps group 0's clear window, which `selector::live`
gives its own group alone. `recursion::app` is unchanged; its `merge`
module (a leaf and the sum of two children's values) moved there from
`morps-snark/tests/app.rs`. `finder::candidate` takes an application.

**Where it differs from §2.3.**

- **The tiles' phases.** Group 0 sends its four tile values and the
  application's three (`App.Preimages`, `App.Digests`, its own
  `App.ChildState`) as at one group; each later group sends its four and
  its own `App.ChildState`, one element more a group.
- **Two terms weighted by group 0.** The application's bit-form shares of
  the landing are group 0's children's, at their weights' sum
  $$ \mathrm{eq}(r_g, 0) $$; and the short sumcheck's claimed transition
  term is $$ \eta^2\, \mathrm{eq}(r_g, 0)\, E $$, since the one-hot
  weight reads group 0's elements of the stacked $$ \hat z $$ (one
  verifier multiplication at `G = 2`). The application's part of the
  landing weight is group 0's of the group weights (one more), and
  `short_value`'s child-state term is the fold of §2.3 (one more).
- **Sites the table did not list:** `Live::stacked` and `selector::live`
  (the application's class stays clear on the stacked axis),
  `StackedMats::of` and `cart::split_in` (the bit-form rows), and the
  short sumcheck's shared runs, at group 0's scale.
- **The test vehicle** is `{A, P}` at the deployed modes, `A` clear and
  `P` padded, with the merge on `A` (`fixed_point::an_application_at_two_groups`),
  not `{S, S°, L}`: the family finder does not close over `{S, S°, L}`
  with or without an application (group 1's `level.system` fold gets no
  claim at the first searched candidate of `L`, "fold 1: shape": both
  groups' `level.system` have one digest there, and the owed plan joins
  every claim on it into group 0's host fold). Before the search's
  hardening (D352) the clear `A` with the merge did not close (its held
  step found no capacity), which is why the measurements below are of a
  padded `A`.

**The four questions of §11** (*measured* at `{A, P}`):

| question | answer |
| --- | --- |
| can `HashLayout::stacked` build a later part's `App.ChildState` from its framing alone | yes: the tile reads the walk's framing, its `TRANSCRIPT` class's base and its child axis, all the part's own before the stack |
| does the Hadamard high half compose with per-group row factors without a copy | yes: `Tables::Halves` holds the groups, group 0's views and `hi` folded by `fold_halves`, the others bound as `Rows` (`round_pass` with no sums) in the first round; checked against the dense run at one and two groups |
| does group 0's application base clear group 1's rows at `A` | yes, at both modes: `Stack::of` built every candidate of the walks |
| does a class of 256 fit a gap of group 0's window at `A` | yes, at both modes (a one-transition class of 256; `with_application` refuses otherwise) |

**Measured** (`check-release`, the meter's one-thread pool, load 33–53;
`A` padded over `(A₀, P₁)`; the one-group reference `S₂` and `S₂` with
the merge; CPU the median of 9 and 6 runs less the grind):

| | `A` | `A` + merge | Δ | `S₂` | `S₂` + merge | Δ |
| --- | --- | --- | --- | --- | --- | --- |
| prover CPU less grind | 245.5 ms | 250.3 ms | +4.8 ms | 204.5 ms | 208.6 ms | +4.1 ms |
| proof peak | 17,222,095 B | 18,507,034 B | +1,284,939 | 16,385,799 B | 17,491,666 B | +1,105,867 |
| step peak | 21,290,953 B | 22,615,980 B | +1,325,027 | 18,879,065 B | 20,012,912 B | +1,133,847 |
| proof bytes | 97,944 | 98,296 | +352 | 93,224 | 93,560 | +336 |
| verifier multiplications | 9,698 | 10,078 | +380 | 8,160 | 8,527 | +367 |
| own `Aux` | 7,256 | 7,582 | +326 | 6,114 | 6,431 | +317 |

The prover's step and proof peaks are within 256 KiB of the one-group
delta. The application's own rows are written from their normal form
(`Builder::csr_normal`). The verifier's 13 multiplications past the
one-group delta are the three above and the second `App.ChildState`
claim's selector terms (*inferred*, not itemized).

**The setup** (*measured* on the merged code, D354's setup,
`check-release`, one thread): `A`'s setup peak goes from 10,750,172 B to
14,572,908 B with the merge (+3,822,736) and what it keeps from
7,799,166 B to 11,560,816 B (+3,761,650), against `S₂`'s +1,317,584 B
and +1,153,049 B (a clear `A` in `prover_memory`'s harness: +3,915,884 B
and +3,787,588 B). The excess over `S₂`'s delta, attributed:

| part | bytes (*measured*) | class |
| --- | --- | --- |
| group 0's `V` is no longer `P`'s level's `V` once its rows gain a bit, so the two roles stop sharing it | about 1.4 MB | inherent |
| group 1's own `V`, held beside its stacked block when group 1 is not at the widest rows | about 1.0 MB | avoidable, not built |
| the stacked `R`'s extra rows | +532,680 B | inherent |

**The prover's CPU at two groups** (*measured*, `check-release`, the
meter's one-thread pool, load 32–48, 30 interleaved rounds of the four
proofs, the same seeds; `A` clear over `(A₀, P₁)`): the merge costs `A`
+9.3 ms less the grind (median) and `S₂` +5.4 ms, so about 3.5 ms
(paired median; quartiles 1.5–9.5 ms, the load's spread) more at two
groups. The phases' medians place it:

| phase marks | excess over `S₂`'s delta | cause |
| --- | --- | --- |
| `sc.views`, `sc.rest_rows`, `sc.shared.*`, `sc.short.*` | +2.0 ms | group 1 at the stack's row bits: `ν` 15 → 16 and `n_e` 15 → 16 with the application on group 0, so `τ`, the host order and `R`'s rows run one bit larger, and the Hadamard run's first round binds group 1's four tables as rows ($$ 4 \cdot 2^{15} $$ products) |
| `fold.round`, `fold.phase2`, `fold.start.7+` | +1.3 ms | the folds of the stacked `V` and `R`, one row bit and one element bit larger |
| `level.p`, `level.lincheck`, `lin.pair` | +0.6 ms | the system's public inputs and the lincheck over the larger stack |
| `pcs.open.columns`, `stmt.consumers`, `stmt.chi.trit` | −1.8 ms | `S₂` deltas with no counterpart at `A`, and the χ layers' noise (*not attributed*) |
| every other phase, each under 0.25 ms | +1.1 ms | spread |

The attributed rows are inherent to stacking every group at the widest
group's row bits (`docs/stacked-groups.md`): group 1, which has no
application, pays the application's row bit (counted on paper for the
Hadamard round alone). Only a stack in which a group keeps its own row
bits would avoid it, a layout change, not built.

---

## 3. Two class sizes in one family

**In code today** (*read*):

- The class is `AppRows.shape.hashes`, set by `Builder::new(hashes)`
  (`morps-snark/src/recursion/app.rs`).
- It is laid out by `HashLayout::with_application(hashes)` and recorded in
  the artifact's level part as `Application { lg_rows, lg_t, hashes }`
  ([`verifier-artifact-format.md`](https://github.com/idealgroup/MORPS/blob/main/docs/verifier-artifact-format.md) §10.5).
- `morps-scsv` fixes it as `HASHES = 128` and `CLASS`
  (`morps-scsv/src/lib.rs`).
- In stage 3's proposal, `RoleSpec::app` is a role's
  ([`family-setup.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-setup.md) §3.2).

So **the class is per artifact already**. `A` at 256 and `P` at 32 are two
artifacts' fields, and nothing names a family-wide class. `morps-scsv`'s
constants become one `Class` a role (§5).

**What a child of class 256 costs its parent `P`** (*measured*, the clear
Shielded CSV key at arity 2, one group,
[`multi-proof-architecture.md`](multi-proof-architecture.md) §5.5):

| | class 128 | class 256 |
| --- | --- | --- |
| permutations to verify it | 1,538 | 1,538 |
| own `Aux` | 5,993 | 5,969 |
| its own proof | 90,328 B | 90,824 B |
| its `D` | 2,625,280 bits | 2,756,352 bits (+5.0%) |

A parent reads a child through its `h`, `a` and `b`
([`multi-proof-architecture.md`](multi-proof-architecture.md) §5.1), and
none of them grows. So `P` pays nothing for `A`'s 256. `A` pays one
committed row and 496 B. The application itself, against none, moved a
padded `S₂` child from 1,540 to 1,545 permutations and from 6,114 to 6,290
own `Aux` (*measured*, the baselines of [`family-setup.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-setup.md)
§7.1 and [`shielded-csv-implementation.md`](shielded-csv-implementation.md)
§5).

---

## 4. Dummies and chain starts

### 4.1 Where dummies sit

| step | slot 0 | slot 1 | why it is sound |
| --- | --- | --- | --- |
| **genesis** (`A.Genesis`) | dummy `A` | dummy `P` | reads no child (business-logic.md §2.3's rule) |
| an account that **never received**: Exclude, Send | its `A` | dummy `P` | reads slot 0 only |
| **ratchet** (`A.Ratchet`) | dummy `A` | its own `P`, `f = false` | the state comes through `P`: Ratchet opens `σ′` under `ξd.cm` |
| **first receive of a deposit** (`A.ReceiveDeposit`) | its `A` (a genesis or later) | dummy `P` | the deposit is consensus's sigil, checked in this step |
| **first receive of a sent coin** (`A.Receive`) | its `A` | the coin's `P` | both read |
| **prepare** (`P.Prepare`) | its `A` | — | never a dummy: Prepare opens `σ_0` as `ACCOUNT` |

The chain's first proofs: `A₀ = Genesis` over two dummies, then `P` over
an `A` that has caught up. `P` over a dummy `A` is refused by its rows, so
`P`'s dummy is used only by the finder's analytic fillers, never by a
prover.

### 4.2 Validity flags across two groups

**Claim:** a dummy `P` cannot let an `A` credit a coin.

1. Group 1's flag rows force $$ (1 + v_1)\, \sigma_{1,i} = 0 $$
   ([`business-logic.md`](https://github.com/idealgroup/MORPS/blob/main/docs/business-logic.md) §2.3), so `v_1 = 0` forces
   `σ_1 = 0`.
2. Receive opens `σ_1` as a digest (`child_is(1, ·)`), so
   `σ_1 = 0` would need a preimage of zero.
3. So `σ_1 ≠ 0`, which forces `v_1 = 1` and with it group 1's
   verification of a proof of `P`'s artifact (F8 admission, the compiled
   `sys_P`).
4. The same holds at slot 0 for every `A` transition but Genesis and
   Ratchet, and at `P`'s slot 0.

What links step 1 to step 2 across groups is §2.4's first row: the
application reads group 1's state through group 1's own tile.

**What a flag cannot do.**

- A real `A` proof in slot 1 is no `P`: its `System` step is `sys_P`'s
  tape, and its `Query` step has `P`'s dims.
- A real `P` with `f = true` in a Receive slot is refused, since its
  state is a `FIN` digest and opening it as `PREP` needs a collision.

---

## 5. `morps-scsv` and the wallet

### 5.1 The crate

| file | change |
| --- | --- |
| `morps-scsv/src/lib.rs` | `rows` becomes `account_rows(p)` (six transitions, `Builder::new(256)`) and `prepare_rows(p)` (one, `Builder::new(32)`); `HASHES`, `LG_T` and `CLASS` become `ACCOUNT_CLASS = Class { hashes: 256, lg_t: 3 }` and `PREPARE_CLASS = Class { hashes: 32, lg_t: 0 }`; `index` lists `A`'s six and `P`'s one; the `step!` macro takes the arity (`[Digest; 2]` for `A`, `[Digest; 1]` for `P`) |
| `morps-scsv/src/transition.rs` | delete `coin_proof`, `deposit_coin`, `coin_statement` and Exclude's finalise branch; add `prepare`, `receive_deposit`; `receive` takes `f`; one `credit` function holds Receive's address, replay, history, amount and seal for the three receives, and one `coin_in` the leaf, path and ID (today's `coin_statement` without the body and the statement) |
| `morps-scsv/src/object.rs` | retire `coin_stmt` and `coin` |
| `morps-scsv/src/coin.rs` (built, D363) | `Coin { family, statement, index, leaf, path, proof }` with `Statement::{Prepared { prep, xi }, Finalised { fin }}`, its bytes in and out, and the receiver's native check (§1.4) |
| `morps-scsv/src/testing.rs` | the worked history on the family (§5.2); `Witness` by role (`Account(..)`, `Prepare(..)`), since a mode and a role are types and a case names its artifact |
| `morps-scsv/src/tests.rs` | `the_budgets_hold` per role; the refusal tests per transition; the rows evaluator (`rows_hold`) over each role's rows |

Net src about +80 lines (*estimate*), with the history about +40.

### 5.2 `end_to_end` and `history`

`morps-scsv/tests/history.rs` becomes the family fixture: one family
keygen with both applications (F5's `keygen` over two `RoleSpec`s, label
`morps-scsv`), both prover setups, and the history proved over files.

| case | role | slots |
| --- | --- | --- |
| `alice.genesis` | `A` Genesis | dummy, dummy |
| `alice.deposit` | `A` ReceiveDeposit | `alice.genesis`, dummy |
| `alice.send` | `A` Send | `alice.deposit`, dummy |
| `alice.exclude` | `A` Exclude (`ℓ = newer`) | `alice.send`, dummy |
| `alice.prepare` | `P` Prepare, `f = false` | `alice.exclude` |
| `bob.genesis` | `A` Genesis | dummy, dummy |
| `bob.receive` | `A` Receive | `bob.genesis`, `alice.prepare` |
| `alice.ratchet` | `A` Ratchet | dummy, `alice.prepare` |
| `alice.final` | `P` Prepare, `f = true` | `alice.ratchet` |
| `bob.receive2` | `A` Receive at `f = true`, a second coin of the batch | `bob.receive`, `alice.final` (two receives in a row) |
| `bob.exclude` | `A` Exclude | `bob.receive2`, dummy |
| `alice.deposit2` | `A` ReceiveDeposit | `alice.ratchet`, dummy |
| `alice.exclude2`, `alice.prepare2`, `alice.ratchet2` | a second finalisation | history of two leaves |
| `bob.exclude2`, `bob.send`, `bob.prepare` | with `bob.receive2`, a wallet's turn: Receive, Exclude, Send, Prepare | `bob.receive2`, then each the last |

`morps-scsv/tests/end_to_end.rs` keeps its tests over the new fixture:

- every proof verifies natively, by the verifier's setup and by the
  decider over the family directory;
- the tamper sweep runs on `bob.receive` (an `A` over two real children)
  and on `alice.prepare` (the sent proof);
- `the_accumulator_stays_bounded` asserts each role's counts at every
  proof, `(6, 7)` and `(5, 8)` or what F6 pins;
- `a_false_coin_proof_is_refused` becomes the slot-1 lies: an unproved
  `P` with its flag on or off, a corrupted `P`, a dummy, a `P` of another
  batch, and a `fin` in a Receive.

`the_clear_key_is_found_and_proves` is deleted: the stage-0 measurement
of a clear `S₂` key, which `A` supersedes. A memory test held
`bob.receive` (`A`) and `alice.prepare` (`P`) to budgets recorded afresh.
Since P5 the tests above that only use the family as a workload are
MORPS's, on a synthetic family of its shape, and the rest run through
`morps` alone (§5.6).

### 5.3 Migration

The one-implementation rule (AGENTS.md §2): the Shielded CSV `S₂` key
(`morps_scsv::rows`, the `S₂` fixture, its pins, the 94,056 B proof) is
deleted from `morps-scsv` in the same step that pins the family (S2, §9).
At the owner's request a single key is kept beside it as a benchmark,
crate `morps-scsv-s2` (D357, D370): `morps-scsv`'s seven transitions as
they are, stacked at `A`'s class (256 hashes, `lg_t = 3`, Prepare at
index 6) on one padded role of arity 2 over `(S, 2)`, through `morps`
alone, with the worked history re-filled for it (a Prepare's child in
slot 0, slot 1 empty). It re-implements nothing, so it is not a second
implementation; it is not deployed. Under one key nothing but the
payloads' kind words keeps an account commitment out of a slot that opens
a statement digest, or the reverse (in the family the roles do too); they
suffice short of a SHA3-256 collision (*on paper*, D370). The comparison is
§8's table "One key beside the family"; the old baseline's (0b040efae's
transitions at class 128) is history
([`history/scsv-s2-baseline.md`](history/scsv-s2-baseline.md)). The generic one-role families stay: `S`, `S₂` and the
counter and merge applications of `morps-snark/tests/app.rs` are the
family code at one role, not a second implementation. `morps/tests/library.rs`'s
`shielded_csv_steps_prove_and_false_ones_are_refused` moves to the family.

### 5.4 `morps` and the wallet port

- **`morps`** (`morps/src/lib.rs`): `ARITY = 2` and `Prover(ProverSetup<ARITY>)`
  become one prover and verifier a role, by type:
  `Prover<const K: usize, M>` with `AccountProver = Prover<2, Clear>` and
  `PrepareProver = Prover<1, Pads>`. The bundle becomes the family
  directory, and `Prover::new` takes the role. A wallet that only checks
  coins needs `Verifier` of `P`, which decides over both roles' CART files
  ([`multi-proof-architecture.md`](multi-proof-architecture.md) §7.5).
- **wasm** is a compile target of `morps` (D367): the wallet's own
  bindings export one type a role, since exported browser types are not
  generic ([`wallet-integration.md`](wallet-integration.md) §4).
- **The wallet's `ProofSystem`** ([`wallet-integration.md`](wallet-integration.md)
  §4) changes as follows:
  - **Two proof types**, an associated type a role: `Account<P>` is an
    `A` proof and `Prepared<P>` a `P` proof.
  - **`Coin<P>` stops being a proven statement.** It becomes the bundle
    of §1.4, made by no prover.
  - **The wallet's coin-proof relation goes**, and its receive takes a
    `Coin` and the fetched publication witness.
  - **The wallet's `prepare_sigil`** (added 2026-11-13) is Prepare. The
    disagreement in [`wallet-integration.md`](wallet-integration.md) §3
    ("`prepare_sigil` has no transition") closes.
  - **The recipient-completed payment** is a sender's `f = false` coin.
  - **The order of a payment** in [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md)
    §5.2 becomes: exclude to the tip, prove `P`, sign and publish the
    sigil, hand over coins, ratchet. The finalising Exclude goes.
  - **After proving `P`, Ratchet comes next** (open decision 6).
- **Not verifiable here.** The port lives in a separate checkout this
  session cannot see. Whether it already follows
  [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) §5, what
  its keyfile holds, and its call sites for the coin proof are not checked.
  The counts in [`wallet-integration.md`](wallet-integration.md) §4 are
  from `4f4e14b0` (2026-11-17).

### 5.5 As built (S2, D355)

- **The family** is the library's `morps_scsv::family`
  (`morps-scsv/src/lib.rs`, [`wallet-integration.md`](wallet-integration.md)
  §5.1): `A` (`role::<2, Clear>`, groups `(A, 1)` then `(P, 1)`,
  `account_rows`) and `P` (`role::<1, Pads>`, group `(A, 1)`,
  `prepare_rows`), under `morps_scsv::LABEL`, through
  `morps::Family::keygen` (the finder's search and build).
  No shape is declared by hand; each role's `Declared` is pinned, since
  P5 on the synthetic family of this shape, whose `Declared` are these
  (§5.6). The search closes, and the build at the found shape closes in 8
  rounds with no build stepping off.
- **The history** (relations doc §6) is proved over files: each case
  judged and proved by its role's `morps::Prover` (validating) over its
  children's proof files, an empty slot `None`; each proof decided by the
  family's `morps::Verifier` at its role. Every `A` proof is 95,704 B with
  accumulator `(6, 10)` and every `P` 81,672 B with `(5, 11)`, at every
  depth and transition (S2's `the_accumulator_stays_bounded`, since P5 on
  the synthetic family).
- **The single key goes** (§5.3): `morps-scsv` keeps no one-role key.
  `morps/tests/library.rs`'s Shielded CSV test is deleted, not moved: the
  library loads one role at the padded mode, and `A` is clear; its
  library-only refusals (a bundle without its SC file, a payload short, a
  foreign child) are the generic key's tests there. The library by
  role is S4.
- **A generic fix** (D355): a level's SC file was looked up by its `V`'s
  digest alone. `A`'s group 0 and `P` both verify `A` children, so with an
  application on both roles they share `V` but not `R`, and `P`'s setup
  read the file of `A`'s group 0 (the validating setup refused its `R`,
  the trusting one proved from the wrong one). `cache::objects_of` now
  takes the file holding both declared digests.

### 5.6 As built (P5, D361): the tests on `morps`, the workload in MORPS

`morps-scsv`'s tests name no MORPS crate but `morps`
([`public-api.md`](https://github.com/idealgroup/MORPS/blob/main/docs/public-api.md) §6.5). What runs where:

| test | where | over |
| --- | --- | --- |
| relations, budgets, refusals (`src/tests.rs`) | `morps-scsv --lib` | `morps::testing::holds` |
| every proof decided at its role, refused at the other and at another state; the header's slot | `morps-scsv --test end_to_end` | `Verifier::verify`, `Prover::{check, forge}` |
| the lies of a coin, an account and a Prepare: by files, then forged | `morps-scsv --test end_to_end` | `Prover::check`, `Prover::{unproved, forge}` |
| `the_key_is_pinned`: family key, rows digests and shapes, proof file lengths | `morps-scsv --test end_to_end` | `KeyDir::family_key`, `Rows::digest` |
| a coin received from its file, each lie of the file refused (D363) | `morps-scsv --test coin` | the same history, `Coin::check`, `Verifier::verify` |
| native verifier and verifier setup against the decider; tamper sweeps; `check_zk`, hidden-degree bounds | `morps-snark --test synthetic_family` | the synthetic family |
| the bounded accumulator; `Declared`; census lines; family key, rows digests | `morps-snark --test synthetic_family` | the synthetic family |
| a corrupted child; an `A` forged into `P`'s slot; the rate sweep | `morps-snark --test synthetic_family` | the synthetic family |
| the memory budgets | `morps-snark --test prover_memory` | the synthetic family |

**The pins.** Deleted from `morps-scsv`, with what replaces them:

| deleted | replaced by |
| --- | --- |
| `A`'s and `P`'s `Declared` (`the_family_is_found_and_its_census_is_pinned`) | the synthetic family's, byte-equal (`synthetic_family::the_family_is_found_and_its_census_is_pinned`) |
| the census lines of `bob.receive` and `alice.prepare` | the synthetic family's, byte-equal (the same test) |
| the accumulator `(6, 10)`, `(5, 11)` (`the_accumulator_stays_bounded`) | the same values on the synthetic family |
| `RECORDED_A`, `RECORDED_P` (`tests/prover_memory.rs`) | `RECORDED_SYNTHETIC_A`, `RECORDED_SYNTHETIC_P` in `morps-snark/tests/prover_memory.rs` (new records) |
| (none: new) | `the_key_is_pinned` in `morps-scsv`: the family key, both rows digests and shapes, and the file lengths of `bob.receive` (`A`, 95,346 B: two query positions collide, 864 B under the 96,210 B at distinct positions) and `alice.prepare` (`P`, 82,130 B), each proof plus its header |

The level depends on the rows' shape, not their content, so the census
and `Declared` of the synthetic family equal Shielded CSV's; what differs
is `R`'s content, and so its CART files, the setups' memory and the
prover's time (§8, the last table).

---

## 6. Zero knowledge

**What `P` reveals** to whoever holds a coin: its public item `key ‖ σ_P`,
so the family, the role and `f` (by the kind), and its proof bytes. The
proof is zero knowledge in its whole witness under Lemma Z
([`zk-pads.md`](https://github.com/idealgroup/MORPS/blob/main/docs/zk-pads.md) §13.2), and its schedule is a function of the
artifact alone. The coin's other bytes are protocol data the receiver
needs:

- `prep`'s preimage `(ξd, R, N)` and `ξd`'s `(nf_cur, cm, anchor)`, which
  today's payee also holds as `CoinProof`'s witness
  (`transition::Prepared`);
- or `fin`'s `(R, ℓ_pub, N)`;
- the leaf, `i` and the siblings: [`multi-proof-architecture.md`](multi-proof-architecture.md)
  §7.1, accepted.

**Why only `P` needs pads** (*on paper*, as
[`mixed-modes.md`](https://github.com/idealgroup/MORPS/blob/main/docs/mixed-modes.md) §4.1):

- `A` is never sent, so `A`'s proof is seen only by its owner, or by a
  delegated `A` prover, who sees the account anyway.
- Inside `P`, the clear `A` child is witness. Its transcript, leaves and
  paths are instances of `P`'s Keccak table inside `D`. Its `Aux` is in
  `P`'s `Aux` run, and its block, state and flag are in `P`'s statement
  block, all under `P`'s hiding commitment.
- Its owed claims are folded at `P`'s challenges as public functions of
  public objects.
- `P` sends only its own schedule's messages, each with its own pad, and
  no product of two hidden values outside the `System` step's checked
  `P = A·B`.
- `P`'s slot 0 is always real (§4.1), so even the flag carries nothing.

**What a clear `A` child exposes to `P`'s verifier:** nothing beyond the
shape. That the slot is clear, its dims and its `sys_A` digest are in
`P`'s artifact.

**Applications in `P`.** Prepare's payloads (the account's records, its
blinder, the history path) are rows of `P`'s application class, inside `D`
under the same commitment. The application layer's hiding is not
separately tested ([`shielded-csv-implementation.md`](shielded-csv-implementation.md)
§10, item 5), and that stays open. Every hiding statement above is a paper
argument.

---

## 7. Soundness sketch

**The top statement, first** (to be stated over the generated family
artifact, AGENTS.md §10). Let `K` be the family key of `{A*, P*}`.
Suppose the decider, given the family directory, accepts proof bytes `π`
with header role `P`, public state `σ` and label `morps-scsv`, and decides
its accumulator. Then, except with probability `ε` summed over the nodes
of the tree, an extractor outputs a typed tree `T` rooted at a `P` node
such that:

1. **Typed.** Each node is a run of its role's relation over its children.
   - An `A` node's transition is one of `A`'s six, its slot 0 an `A`
     node or a dummy, its slot 1 a `P` node or a dummy.
   - A `P` node runs Prepare over an `A` node.
   - A dummy's state is zero.
2. **Reachable.** Every `A` node's state is the commitment of an account
   reached from Genesis or ReceiveDeposit leaves by `A`'s transitions, the
   account invariant `I` of [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md)
   §3.3 holding at each.
3. **Meaning of `σ`.** Either
   $$ \sigma = \mathsf{H}_{\mathtt{PREP}}(\xi_d \Vert R \Vert N), \qquad \xi_d = \mathsf{H}_{\mathtt{XI}}(nf_{cur} \Vert cm \Vert \ell) , $$
   with `cm` a reachable account whose `anchor = ledger_state = ℓ`,
   `nf_cur` its key and `(R, N)` its pending tree; or
   $$ \sigma = \mathsf{H}_{\mathtt{FIN}}(R \Vert \ell_{pub}.root \Vert N \Vert \ell_{pub}.N) $$
   is a leaf of a reachable account's history tree.

**Its consumer's corollary** (what a verified Receive
means). The credited coin is a leaf at `i < N` of a pending tree `(R, N)`
that a reachable account finalised. The sigil was published at `ℓ_pub` as
the first publication of that account's `nf` after its last finalisation.
The coin's recipient is this account's address, and its ID was not in the
received set. This is today's `CoinProof ∘ Receive` guarantee
([`shielded-csv.md`](shielded-csv.md) §9.5, §9.7).

**Lemmas stage 5 writes** (names, not numbers):

| lemma | statement | from |
| --- | --- | --- |
| **Typed** | extraction over a tree whose nodes are typed by role and whose slots are typed by group | [`accumulation-soundness.md`](https://github.com/idealgroup/MORPS/blob/main/docs/accumulation-soundness.md) §3.10 over a typed tree; [`mixed-modes.md`](https://github.com/idealgroup/MORPS/blob/main/docs/mixed-modes.md) §5.3 |
| **Roles** | a child in group `g` is a proof of role `r_g`'s artifact | F8 admission, `sys_{r_g}` compiled into `V`, `R` and `level.system_g`, the group's query dims |
| **Flags** | in every group, `v_c = 0 ⇒ σ_c = 0`, and `σ_c ≠ 0 ⇒` the child verifies | [`business-logic.md`](https://github.com/idealgroup/MORPS/blob/main/docs/business-logic.md) §2.3, per group |
| **States** | the application's `ChildState(i + 2^8 k)` is bit `i` of the state that group `g(k)` verified | G8 (§2.4) |
| **Rows** | group 0's high half proves the selected transition over `(σ, payloads, digests, child states)` | [`business-logic.md`](https://github.com/idealgroup/MORPS/blob/main/docs/business-logic.md) §10 at the stacked run's weight |
| **Kinds** | an opening of `σ_k` as kind `X` is a digest of an `X` payload; with Roles, `A` states are `ACCOUNT`, `P` states `PREP` or `FIN` | collision resistance of `H` |
| **Invariant I** | every `A` transition keeps the anchor invariant | [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md) §3.3, §4 |
| **Invariant H** (new) | every `FIN` leaf in a reachable account's history was appended by a Ratchet whose publication check held at that leaf's `ℓ_pub` | Receive at `f = true` relies on it: only Ratchet appends to the history (`ratchet.history`), Genesis starts it empty |
| **Prepare** | `prep` implies `anchor = ledger_state` and `ξd` over the account's own `nf_cur` and `cm` | §1.2 |
| **Receive** (both `f`), **ReceiveDeposit** | each gives the corollary above | today's CoinProof / DepositCoin with Receive, by Invariant H for the second |

**A fork is today's.** The account's `A` can be extended after its `P`,
for example by a Receive, while Ratchet continues from `ξd.cm`. Only one
sigil under `nf_cur` is published: the sigil's window and the exclusion
prevent a second. So the branch that did not ratchet can never finalise
again, and coins credited on it are lost to it. They are not
double-credited on the live branch: a coin ID is checked per branch, and
the dead branch never spends. Today's finalising Exclude can likewise be
retried from an older account proof ([`shielded-csv.md`](shielded-csv.md)
§6). Open decision 6.

**The gate executable** (AGENTS.md §10, "satisfied before proved"):
`end_to_end`'s chain over files, each proof handed to the decider as
untrusted bytes, honest and tampered, at the generated family artifact.

---

## 8. Sizes and cost

*Measured* in S2 (D355) on the first proofs that verified: `bob.receive`
(`A` over `bob.genesis` and `alice.prepare`) and `alice.prepare` (`P` over
`alice.exclude`), beside `{A, P}` without applications (`A` over `A₀` and
`P₁`, `P` over `A₀`, `morps-snark/tests/prover_memory.rs`'s steps) and
beside the one-group reference, clear `S₂` without and with `A`'s
application (`alice.send` over `alice.deposit` and `bob.genesis`, both
real, under the single key S2 deleted). One process, `check-release`, the
meter's one-thread pool, the pinned seeds, five runs each, CPU the median;
load 52–56. Byte figures are the same in every run. "Proof bytes" here
and below are the proof (stream and trailer); its file adds the header,
506 B at `A` and 458 B at `P` (96,210 B and 82,130 B at distinct query
positions).

| | `A` | `A` + its application | Δ | `P` | `P` + Prepare | Δ | clear `S₂` | + `A`'s application | Δ |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| proof bytes (ρ = 1/64) | 94,328 | 95,704 | +1,376 | 80,920 | 81,672 | +752 | 89,496 | 90,824 | +1,328 |
| stream bytes | 68,544 | 68,928 | +384 | 52,160 | 52,416 | +256 | 63,712 | 64,048 | +336 |
| own `Aux` as a child | 6,838 | 7,094 | +256 | 5,806 | 6,088 | +282 | 5,843 | 5,969 | +126 |
| verifier multiplications | 9,137 | 9,613 | +476 | 7,734 | 8,177 | +443 | 7,808 | 8,074 | +266 |
| FS blocks | 1,169 | 1,173 | +4 | 992 | 999 | +7 | 1,099 | 1,104 | +5 |
| permutations to verify | 1,603 | 1,607 | +4 | 1,426 | 1,433 | +7 | 1,533 | 1,538 | +5 |
| `D`, bits | 2,430,336 | 2,703,488 | +273,152 | 1,297,664 | 1,335,680 | +38,016 | 2,484,992 | 2,756,352 | +271,360 |
| accumulator | (6, 10) | (6, 10) | | (5, 11) | (5, 11) | | (5, 2) | (5, 2) | |
| prover CPU | 242.6 ms | 262.8 ms | +20.2 | 144.4 ms | 152.2 ms | +7.8 | 195.0 ms | 212.9 ms | +17.9 |
| prover CPU less the grind | 240.3 ms | 257.7 ms | +17.4 (×1.07) | 134.5 ms | 150.3 ms | +15.8 (×1.12) | 193.4 ms | 212.5 ms | +19.1 |
| proof peak | 16,660,039 | 21,186,450 | +4,526,411 | 11,737,902 | 15,467,464 | +3,729,562 | 16,120,807 | 20,760,618 | +4,639,811 |
| step peak | 20,713,161 | 25,384,411 | +4,671,250 | 14,021,471 | 17,779,348 | +3,757,877 | 18,624,521 | 23,392,623 | +4,768,102 |
| setup peak | 10,552,222 | 19,716,171 | +9,163,949 | 10,552,222 | 19,716,171 | +9,163,949 | 4,445,551 | 10,137,311 | +5,691,760 |
| setup kept | 7,685,948 | 14,320,022 | +6,634,074 | 7,380,522 | 14,009,909 | +6,629,387 | 3,648,685 | 8,080,806 | +4,432,121 |

`P`'s grind is 9.9 ms without its application and 1.9 ms with (the nonce
count is the transcript's), so its total CPU moves less than its CPU less
the grind. The padded `S₂` reference moves alike (+23.4 ms, +4,687,319 B
proof peak, +1,824 B).

**Attribution** (each difference over 1 ms or 256 KiB, by the
`morps_core::probe` phase marks of the same runs):

| proof | phase | Δ CPU | Δ peak | cause | class |
| --- | --- | --- | --- | --- | --- |
| `A` | `sc.views`, `sc.shared.*`, `sc.short.*`, `sc.rest_rows`, `sc.landing` | +7.2 ms | +4.5 MB (`sc.shared.bind`) | the application's rows in group 0's high half of the Hadamard run and the short sumcheck (one group: +9.2 ms, +4.6 MB) | inherent |
| `A` | `stmt.chi.*` | +7.8 ms | +0.7 MB | 256 more instances in the Keccak region's χ layers (`D` +273 Kbit, one group +271 Kbit) | inherent |
| `A` | `fold.*` | +3.6 ms | +0.75 MB | owed folds of the children's `R`, each of which now carries its role's application rows (one group: +0.3 ms) | inherent to applications on both roles |
| `A` | `level.p` | +0.8 ms | +1.6 MB | the application's tiles in `p` | inherent |
| `P` | `fold.*` | +9.2 ms | +3.7 MB (`fold.round`), +6.0 MB transient (`fold.start.1`) | `P`'s owed claim on `A`'s `R`, which holds `A`'s application rows (1.40M bit-form entries) and twice its element cube: the fold engine's dense phase two over its column cube | not `P`'s application: `A`'s, as `P` folds it |
| `P` | `stmt.chi.*` | +3.1 ms | | Prepare's 32 instances | inherent |
| `P` | `sc.*` | +1.8 ms | +2.2 MB | Prepare's rows in the high half, which doubles `P`'s SC row index | inherent |
| `P` | `level.p` | +1.5 ms | +1.1 MB | the application's tiles | inherent |
| both | setup (`h.setup.vr`, `h.setup.key`) | +6.2 ms | +9.2 MB peak, +6.6 MB kept | a role's setup holds every role's objects (D354): `A`'s rows in the stacked `R` (one group: +4.4 MB kept), `P`'s `R` over `A`'s children with Prepare's rows, and both prover keys' grown parts (+2.5 MB at `h.setup.key`) | not the application at one group: the family's two roles |
| `A`, `P` | `pcs.open.grind` | +3.3 / −8.1 ms | | the grind's nonce count | not the application |

No proof allocates over a full index space of $$ 2^{20} $$ entries:
`P`'s whole proof peaks at 15.5 MB, and `A`'s peaks are the one-group
reference's plus 0.75 MB. Not traced by allocation size.

**Acceptance** (§8's criterion, open decision 9): `P` with its
application within 1.5 KB of `P` without, **met** (+752 B); `A`'s prover
CPU within 1.1 times `A` without, **met** (×1.07 less the grind, ×1.08
total, at load 52–56). `A` costs `A` without plus what its application
adds at one group: within 1.7 ms CPU and 113 KB proof peak of the clear
`S₂` delta. `P` costs `P` without plus its application plus `A`'s
application folded through `R_A`; the second is the larger.

**The coin file** is `P`'s proof file (82,130 B: the 81,672 B proof and
its 458 B header) plus 1,070 B (`f = true`) or 1,198 B (`f = false`):
83,200 B or 83,328 B (*measured*, `tests/coin.rs`, D363). Its proof is
−13% on the single key's 94,024 B proof (D360).

**Rate sweep** (*measured* from shapes at S2, `morps-scsv`'s
`end_to_end::the_rate_sweep`; since P5 `morps-snark`'s
`synthetic_family::the_rate_sweep`,
`ρ_A = 1/64`; each a proof-size bound, the proof at `n_queries` distinct
positions):

| `ρ_P` | `P` + Prepare | `P` without ([`family-setup.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-setup.md) §7.5) | Δ | `A` + its application | `A` without | `P`'s opening | rounds, stepped off |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1/64 | 81,672 B | 80,920 B | +752 | 95,704 B | 94,328 B | $$ 2^{15} $$, 31 queries, grind 16 | 8, none |
| 1/256 | 75,688 B | 75,016 B | +672 | 95,272 B | 93,784 B | $$ 2^{17} $$, 23 queries, grind 15 + 4 | 9, rounds 2 and 3 of both roles |
| 1/1024 | 71,800 B | 70,904 B | +896 | 95,304 B | 93,256 B | $$ 2^{19} $$, 18 queries, grind 15 + 8 | 8, none |

The coin file at `ρ_P = 1/1024` is about 73.5 KB (the 71,800 B proof,
its header and 1,198 B at `f = false`; *modelled*, the header taken as at
1/64), its proof −24% on the single key's 94,024 B. Each point's search closes; a step-off is a build before the
closing round (`build_family`).

**The family directory** is 20 files, 6,491,263 B (6,482,527 B at
`D_W = 10`), against 19 and 3,947,214 B without applications: `A`'s
stacked SC file is 2,290,112 B, and the two one-group SC files over `A`'s
children, `A`'s group 0's and `P`'s, are 1,644,704 B and 915,472 B. Without applications those two are
one file.

**One key beside the family** (D370, *measured* 2026-11-30 with a
harness over `morps-snark`'s `ProofStats` and the meter, not kept): the
key of `morps-scsv-s2` (padded, arity 2 over `(S, 2)`, the seven
transitions at class 256, §5.3) beside the family's `bob.receive` (`A`)
and `alice.prepare` (`P`), each over its real children through a setup
built as a prover starts. One process, `check-release`, the meter's
one-thread pool, the pinned seeds, three runs each, CPU the fastest run;
load 20–30 (`uptime`), so the CPU figures are loose. Byte figures are the
same in every run, and `A`'s are at distinct query positions: under the
test's seed two of `bob.receive`'s positions collide, and that one file
is 864 B shorter. The table is as measured before the window became a
network parameter (D371), which adds 16 B of header to every file and
nothing to a proof's stream. Since then every proof file of the history
under the single key is 95,349 B, whichever transition it runs, beside
`A`'s 96,226 B and `P`'s 82,146 B, and its directory is 1,986,658 B (the
family's 4,078,153 B); `morps-scsv-s2`'s and `morps-scsv`'s `end_to_end`
pin them. Its keygen took 4.4 s. `morps-scsv-bench` measures both keys'
times, heap and bytes side by side (README.md, "Bench").

| | single key `bob.receive` | single key `alice.prepare` | `A` `bob.receive` | `P` `alice.prepare` |
| --- | --- | --- | --- | --- |
| proof bytes (ρ = 1/64) | 95,016 | 95,016 | 95,704 | 81,672 |
| proof file bytes | 95,333 | 95,333 | 96,210 | 82,130 |
| stream bytes | 64,768 | 64,768 | 68,928 | 52,416 |
| own `Aux` as a child | 6,329 | 6,329 | 7,094 | 6,088 |
| verifier multiplications | 8,556 | 8,556 | 9,613 | 8,177 |
| FS blocks | 1,111 | 1,111 | 1,173 | 999 |
| permutations to verify | 1,576 | 1,576 | 1,607 | 1,433 |
| accumulator | (5, 2) | (5, 2) | (6, 10) | (5, 11) |
| prover CPU | 233.3 ms | 177.6 ms | 249.4 ms | 145.3 ms |
| prover CPU less the grind | 225.9 ms | 176.0 ms | 249.0 ms | 144.2 ms |
| proof peak | 20.17 MiB | 20.15 MiB | 20.23 MiB | 14.76 MiB |
| setup peak | 7.50 MiB | 7.50 MiB | 12.79 MiB | 12.51 MiB |
| setup kept | 7.22 MiB | 7.22 MiB | 12.30 MiB | 12.01 MiB |

**The window at depth 15** (D364, *measured*): the harness of
[`history/scsv-s2-baseline.md`](history/scsv-s2-baseline.md) at `D_W = 10` and at `D_W = 15` on the same
fixtures, three processes each alternating, `check-release`, the meter's
one-thread pool, the pinned seeds, three runs a process, CPU the fastest
run and the median of the three processes; load 11–30 (`uptime`). Byte
figures are the same in every run. Only Exclude's rows move: 15 more
hashes, 136 more rows, 31,068 more bit-form entries (1,404,813 →
1,435,881 in `A`); `lg_rows` stays 12, and `P`'s rows are byte-equal.

| | `A` `bob.receive`, `D_W = 10` | `D_W = 15` | Δ | `P` `alice.prepare`, `D_W = 10` | `D_W = 15` | Δ |
| --- | --- | --- | --- | --- | --- | --- |
| proof bytes, at distinct query positions | 95,704 | 95,704 | 0 | 81,672 | 81,672 | 0 |
| stream bytes | 68,928 | 68,928 | 0 | 52,416 | 52,416 | 0 |
| own `Aux` as a child | 7,094 | 7,094 | 0 | 6,088 | 6,088 | 0 |
| verifier multiplications | 9,613 | 9,613 | 0 | 8,177 | 8,177 | 0 |
| FS blocks | 1,173 | 1,173 | 0 | 999 | 999 | 0 |
| accumulator | (6, 10) | (6, 10) | | (5, 11) | (5, 11) | |
| prover CPU | 247.1 ms | 247.7 ms | +0.6 | 143.3 ms | 146.9 ms | +3.6 |
| prover CPU less the grind | 245.8 ms | 247.3 ms | +1.5 | 142.3 ms | 145.8 ms | +3.5 |
| proof peak | 20.20 MiB | 20.23 MiB | +0.03 | 14.80 MiB | 14.81 MiB | +0.01 |
| step peak | 24.21 MiB | 24.23 MiB | +0.02 | 17.00 MiB | 17.01 MiB | +0.01 |
| setup peak | 18.80 MiB | 18.83 MiB | +0.03 | 18.80 MiB | 18.83 MiB | +0.03 |
| setup kept | 13.66 MiB | 13.67 MiB | +0.01 | 13.36 MiB | 13.38 MiB | +0.02 |

The level is unchanged: `Declared`, the census lines and every size
depend on the rows' shape, which is unchanged. The pinned `bob.receive`
file is 864 B shorter at `D_W = 15` because two of its query positions
collide ([proof-format.md](https://github.com/idealgroup/MORPS/blob/main/docs/proof-format.md) §3.5), the transcript having moved with
the key; every other `A` file of the history is the 96,210 B at distinct
positions. By the `morps_core::probe` marks, `A`'s CPU moves by about
+1.8 ms in `sc.views`, `sc.rest_rows`, `sc.shared.bind` and
`sc.short.elems` (Exclude's rows in group 0's high half: inherent) and
−1.4 ms in `pcs.open.grind` (the nonce count, not the change). `P`'s
+3.5 ms is +1.3 ms in `fold.*`, `v.stmt.folds` and `sc.*` (`A`'s larger
`R` as `P` folds it: inherent to Exclude's rows, as `P` folds `A`'s), and
otherwise spread over phases whose work did not change
(`pcs.commit.encode` +0.9 ms): load noise, not traced at a low load. No
peak moves by 256 KiB. The directory is 8,736 B larger (§8, above).

**The synthetic family beside Shielded CSV's** (P5, D361, D364,
*measured*): `bob.receive` (`A` over `bob.genesis` and `alice.prepare`)
and `alice.prepare` (`P` over `alice.exclude`) of each, through
`ProverSetup::of_family` as a prover starts, the synthetic family's in
`morps-snark`'s `prover_memory`, Shielded CSV's with the harness of
[`history/scsv-s2-baseline.md`](history/scsv-s2-baseline.md), two processes a minute apart. `check-release`,
the meter's one-thread pool, the pinned seeds, three runs each, CPU the
fastest run; load 18–24. Byte figures are the same in every run.

| | synthetic `A` | Shielded CSV `A` | Δ | synthetic `P` | Shielded CSV `P` | Δ |
| --- | --- | --- | --- | --- | --- | --- |
| bit-form entries | 1,435,679 | 1,435,881 | −0.01% | 33,572 | 33,424 | +0.4% |
| proof bytes, at distinct query positions | 95,704 | 95,704 | 0 | 81,672 | 81,672 | 0 |
| stream bytes | 68,928 | 68,928 | 0 | 52,416 | 52,416 | 0 |
| own `Aux` as a child | 7,094 | 7,094 | 0 | 6,088 | 6,088 | 0 |
| verifier multiplications | 9,613 | 9,613 | 0 | 8,177 | 8,177 | 0 |
| FS blocks | 1,173 | 1,173 | 0 | 999 | 999 | 0 |
| permutations to verify | 1,607 | 1,607 | 0 | 1,433 | 1,433 | 0 |
| accumulator | (6, 10) | (6, 10) | | (5, 11) | (5, 11) | |
| prover CPU | 247 ms | 248 ms | −0.4% | 142 ms | 147 ms | −3.4% |
| prover CPU less the grind | 246 ms | 247 ms | −0.4% | 140 ms | 146 ms | −4.1% |
| proof peak | 20.38 MiB | 20.23 MiB | +0.7% | 14.08 MiB | 14.76 MiB | −4.6% |
| step peak | 24.39 MiB | 24.23 MiB | +0.7% | 16.28 MiB | 16.97 MiB | −4.1% |
| setup peak | 17.70 MiB | 18.83 MiB | −6.0% | 17.70 MiB | 18.83 MiB | −6.0% |
| setup kept | 12.96 MiB | 13.67 MiB | −5.2% | 12.66 MiB | 13.38 MiB | −5.4% |

Every figure of the level (sizes, `Aux`, multiplications, blocks,
permutations, accumulator, `Declared`, the census lines and the rate
sweep's three points) is equal: it depends on the rows' shape alone.
Shielded CSV's pinned `bob.receive` proof is 94,840 B, its query
positions colliding once; the synthetic one's do not. The setup's
figures are 5–6% lower: the three SC files, which hold the rows in `R`,
are 4,419,152 B against 4,850,288 B (−8.9%; `A`'s stacked file 2,077,392
against 2,290,112 B), the synthetic rows being more regular (unit and
packing-basis coefficients only, wide rows that repeat a link's check),
which the CART encoding stores in fewer bytes. *Reasoned*, not traced.
`P`'s proof and step peaks are 4–5% lower for the same cause: `P` folds
`A`'s `R`. The CPU gaps are within the noise of a load of 20.

---

## 9. Build plan

Lines are Rust, *estimates*, net of deletions. Every step compiles and
passes its targeted test alone. Iterate with `--profile check-release`.
`--release` is used once, in S5, for timing. No step runs the workspace
suite; the last step's PR runs it once.

| step | what | src | tests | pins | format | the test that proves it |
| --- | --- | --- | --- | --- | --- | --- |
| **G1** an application at two groups (*built*, D351, §2.5) | §2.3: `stacked` and the per-group `App.ChildState`, `Stack::of`, `short_value`, the Hadamard high half, the call order in `finder::step` and `case`, `candidate` with an application. Test: `{S, S°, L}` with `morps-snark/tests/app.rs`'s `merge` transition on `L`, reading both groups' states. It proves over two real children and over a dummy in the unread slot. A dummy in a read slot is refused, two swapped states are refused, and it is decided from files with a tamper sweep | +130 | +120 | none move: at one group every function is today's (`S`, `S₂`, the clear twins, the counter's `the_cost_of_an_application`, the Shielded CSV `S₂` key); new: `L`'s census line with the application | no | `-p morps-snark --test fixed_point -- an_application_at_two_groups` (new), then `-p morps-snark --test app` for the one-group pins; engine: `-p morps-sumcheck --lib hadamard` |
| **S1** the relations by role | §1, §5.1: transitions, rows by role, classes, kinds, the history's witnesses. No proof | +80 | +60 | `the_budgets_hold` moves: CoinProof and DepositCoin go, Exclude 124 → 121, four new rows, class 128 → 256 and 32. `every_honest_step_satisfies_its_rows`' case count moves. Each is explained in the PR | no | `-p morps-scsv --lib` (rows evaluator, budgets, refusals) |
| *(stage 3)* F5, F6 | family finder and keygen with `RoleSpec::app`; the `{A, P}` measurement and the go | — | — | — | no | stage 3's |
| **S2** the family keygen and the history proved (*built*, D355, §5.5, §8) | §5.2: `history.rs` and `end_to_end.rs` over the family; the `S₂` key path deleted (§5.3) | −20 | +200 (−150) | the Shielded CSV `S₂` census and its 94,056 B go; new: `A`'s and `P`'s census lines with applications, their `Declared` | no | `-p morps-scsv --test end_to_end` (slow tier, `test = false`, named) |
| **S3** the coin bundle (built as P6, D363) | §1.4: the loader type, its bytes, the receiver's native check; one `end_to_end` case receives from a decoded bundle | +80 | +60 | none | no | `-p morps-scsv --lib coin`, then `--test coin` (built: its own slow binary on the tests' history) |
| **S4** `morps` by role | §5.4: provers and verifiers by role over the family bundle | +60 | +60 | `morps/tests/library.rs`'s Shielded CSV test moves to the family | no | `-p morps --test library` |
| **S5** budgets and timing | `prover_memory` per role recorded; `proof_meter` at the stated conditions (load, `RAYON_NUM_THREADS=1`, the pinned seed, CPU beside wall); the §8 criterion | +0 | +60 | `morps-scsv`'s memory test's `RECORDED` re-recorded for `A` and `P` (since P5 the synthetic family's, §5.6) | no | `-p morps-snark --test prover_memory`, the only `--release` run |
| **S6** the Python decider | after F7: a family-with-applications fixture through `emit_fixtures`; Python decides `A` and `P` | +10 (emitter), Python +20 | KATs | new Python KATs | no | `python -I -m pytest python/morpsa/test_decider.py -k family` |

About **+340 src and +410 tests** in Rust, net (*estimate*: +560 test lines written, 150 deleted).

**Dependencies.** G1 and S1 are independent and can run in parallel. S2
needs both, and F5 with the go of F6. S3 and S4 need S2. S5 comes last,
then S6 after F7.

**Docs change with the code** (AGENTS.md §9):

- G1: [`lowering.md`](https://github.com/idealgroup/MORPS/blob/main/docs/lowering.md) §5.2 (G8 replaces the refusal),
  [`stacked-groups.md`](https://github.com/idealgroup/MORPS/blob/main/docs/stacked-groups.md) §10, and
  [`business-logic.md`](https://github.com/idealgroup/MORPS/blob/main/docs/business-logic.md) §5.3 (one `App.ChildState` a
  group);
- S1: [`shielded-csv.md`](shielded-csv.md) §1.3 (kinds), §8–§10, and
  [`shielded-csv-implementation.md`](shielded-csv-implementation.md) §5
  and §7;
- S2: [`multi-proof-architecture.md`](multi-proof-architecture.md) §2 and
  §8, and [`code-map.md`](https://github.com/idealgroup/MORPS/blob/main/docs/code-map.md);
- S3: [`shielded-csv-compatibility.md`](shielded-csv-compatibility.md)
  §4.7–§4.9 and §6;
- S4: [`wallet-integration.md`](wallet-integration.md) §4–§5.

Lean goes stale at the typed tree and the application at two groups. It
is not touched.

---

## 10. Open decisions for the owner

1. **Which group carries the application** (§2.2). Recommended: group 0,
   as [`stacked-groups.md`](https://github.com/idealgroup/MORPS/blob/main/docs/stacked-groups.md) §10 agreed and the setup,
   statement and workload already assume. The alternative is a stack-wide
   application half: a new column block of `R` outside the group
   coordinate, or the rows in every group's `R_g`, which doubles the
   application's 0.65 MB.
2. **Receive transitions** (§1.1). Decided (owner, 2026-11-28): Receive
   is one transition for a prepared and a finalised coin, `f` selecting
   whether publication is checked. ReceiveDeposit stays its own
   transition (recommended: one block of all three is about 3,620 rows of
   4,095 on the model, and merging it saves nothing).
3. **Tiles a step at class 256.** Exclude at `k` tiles is `37 + 28k`
   hashes, so 256 admits `k = 7` (233 hashes): a dormant span takes
   $$ \lceil T / (7B) \rceil $$ steps instead of $$ \lceil T / (3B) \rceil $$.
   Recommended: keep `k = 3` in stage 4. `k = 7` adds four tiles' rows
   (about 900 each, *modelled* from Exclude's 3,566 at three) to Exclude, which passes `2^{12}` rows, and changes the wallet's
   witness. Revisit with a measurement.
4. **(i) The previous ledger root inside the block leaf.** Decided
   (owner, 2026-11-28): not done. What it would have been:
   It would make an extension one path instead of two: a prefix costs
   `D_L + 1 = 17` instead of `2 D_L = 32`. On paper:
   - publication becomes 9 + 17 + 17 = 43;
   - Receive (`f = false`) becomes 129, Exclude 106 and the `f = true` part 85;
   - with `D_L = 12` too, Receive becomes 117, which would fit a class of
     128 in `A`.

   It is a consensus format change, and the stored root must be
   authenticated by consensus. Class 256 is decided and *measured* small,
   and (i) does not reach 128 at `D_L = 16`.
5. **(ii) Whether `D_L = 16` stays.** Decided (owner, 2026-11-28): it
   stays; class 256 carries it. At `D_L = 12`
   publication is 9 + 13 + 24 = 46, Receive (`f = false`) is 139 and
   Exclude 101, with a capacity of 16.7M blocks against 4.3G. The class is 256 either way, so the saving is `A`'s witness
   only, and `P` pays nothing.
6. **What comes after `P`** (§7, "a fork is today's"). Decided (owner,
   2026-11-28): a user forking their own account is not a concern.
   Consensus admits one sigil a nullifier, so at most one of two
   conflicting `P`s is ever published and credited, as with today's
   retried finalising Exclude. Ratchet-next is a wallet rule: after
   proving `P`, the account's next step is Ratchet, and receives wait
   for it. The alternative is a Ratchet over the
   account's latest `A` in slot 0 that proves it extends `ξd.cm`. That is
   new rows and a new relation, for a case the wallet can avoid.
7. **Retired kinds** (§1.3). Recommended: `COIN_STMT` and `COIN` retired,
   their numbers never reused, and `FIN` marked as needed for soundness.
8. **Deleting today's `S₂` key in S2** (§5.3). Recommended: yes, by the
   one-implementation rule. The alternative of keeping it until the wallet
   port moves would mean two implementations of every relation.
9. **The stage-4 acceptance criterion** (§8). Recommended as written.

---

## 11. Not checked

- **Every hash count in §1 is on paper,** recombined from gadget counts.
  Only today's counts are measured (`the_budgets_hold`). Prepare's 18 and
  the receives' 159, 100 and 132 are not run.
- **The row counts of §1.1 are modelled.** That `A`'s `lg_rows` stays 12
  is not checked, and S1 asserts it.
- **G8 is built (§2.5)** and its four build questions answered there, at
  `{A, P}` with toy applications; S2 proved the Shielded CSV rows at two
  groups, the family finder closing with both applications (§5.5).
- **The coin sizes** of §1.4 are the coin file's, measured (S3 built as
  P6, D363). The proof sizes of §8 are measured.
- **S2 did not check:** the application's hiding at `P` beyond the
  layout's zero-knowledge facts and the tape's hidden-degree bounds; an
  `A` in `P`'s slot as a proof (the parent's workload does not place it,
  so only the file's refusal is a verdict); the Python decider on the
  family (S6); the setup's +2.5 MB at `h.setup.key`, not itemized by
  object; the largest single allocation, not traced.
- **The soundness of §2.4 and §7 is a paper argument.** Invariant H and
  the fork argument are new. Neither the Lean development nor any test
  covers an application at two groups.
- **The zero knowledge of §6 is on paper.** The hiding of application
  witnesses is untested, as today.
- **The wallet port could not be seen** (§5.4). Neither could any
  consensus code that would follow options (i) or (ii).
- **The two SC-file sizes** of [`family-setup.md`](https://github.com/idealgroup/MORPS/blob/main/docs/family-setup.md) §5.3
  (1,421,392 B) and [`shielded-csv-implementation.md`](shielded-csv-implementation.md)
  §5 (1,769,664 B) are not reconciled here.
- **The files another session is editing** were read at `HEAD`
  (`fbaf90c5f`). Their uncommitted state (F5 in progress) may already
  differ.
