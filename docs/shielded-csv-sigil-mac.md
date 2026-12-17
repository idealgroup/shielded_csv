# Shielded CSV: MAC-authenticated sigils

**Status:** built in `morps-scsv` at the level of relations: the records,
the seven transitions of `A` and Prepare, the worked history with a
Disprove of each kind, and the coin file. Hash, pool and row counts in §6 are
*measured* at the rows. The soundness argument of §8 is a sketch, not a
statement in the sense of MORPS `AGENTS.md` §10, and §10 lists what is not built or
not checked. The wallet, node and command line follow it in `shielded-csv-core`,
`shielded-csv-wallet`, `shielded-csv-node` and `shielded-csv-cli`
([`wallet.md`](wallet.md), [`consensus.md`](consensus.md)); §10 items 14
to 17 say where they differ from the PR and what they leave out. It came
from reviewing
[idealgroup/shielded_csv#318](https://github.com/idealgroup/shielded_csv/pull/318)
("the PR"). [`shielded-csv-relations.md`](shielded-csv-relations.md) and the
other Shielded CSV documents still describe the layout before this change.

---

## 1. Goal

At the PR's base, consensus version 24, a sigil is authorised by a
Schnorr signature alone, and the first
sigil published under a nullifier wins. Whoever can forge Schnorr can
publish first under an account's nullifier and block it for good.

The PR adds a MAC under a key only the owner holds. The winner is the
**first sigil with a valid MAC**. Schnorr stays, so that a classical third
party cannot publish under someone else's nullifier. Consensus cannot check
the MAC, so the owner's proofs show that every earlier sigil under the
nullifier has an invalid one.

This document keeps that rule and changes how it is proved:

1. All disproving is in Exclude. Ratchet and Receive never see the MAC key.
2. Ratchet and Receive share one check: *our sigil is the next entry after
   the point the owner excluded through*.
3. A sigil commits to the part of the account Exclude cannot change, so the
   owner can keep excluding after signing and the sigil stays the same.
4. There is no third proof type and no continuation proof.

## 2. Terms

| term | meaning |
| --- | --- |
| `nf` | nullifier: the hash of the Schnorr publication key |
| `K`, `C` | MAC key and its commitment `C = H_KEYCOMMIT(K)` |
| `d` | sigil digest (§3.2) |
| `t` | tag: `H_TAG(d, K)` |
| list | consensus's per-nullifier list of accepted `(d, t)` (§4) |
| `q` | a head of that list: the point the owner has disproved through |
| excluded point | `(q, anchor)`: the list head and the ledger the owner has excluded through |
| core | the part of the account a sigil commits to (§3.1) |

## 3. Records

All are proven records in the existing format: one 128-byte block, fields
from byte 0, kind word at 120–127.

### 3.1 The account

Today `cm = H_ACCOUNT(keys, ledger, coins, blind)`, and the ledger record
holds the ledger state, the anchor and the finalisations together. The
sigil commits to `cm`, so any Exclude step changes what a sigil would
commit to.

| record | fields (bytes) |
| --- | --- |
| `H_CORE` | keys 0–31, coins 32–63, finalisations root 64–95, finalisations count 96–103, blind 104–119 |
| `H_EXCL` | `q` 0–31, anchor root 32–63, anchor count 64–71, `x` 72–103 |
| `H_ACCOUNT` | core 0–31, excl 32–63, ledger-state root 64–95, ledger-state count 96–103, mode 104 |
| `H_KEYS` | id 0–31, slot of the current keys 32–63, slot of the next keys 64–95 |
| `H_KEYSLOT` | `nf` 0–31, `C` 32–63 (the PR's kind `0x41`) |
| `H_KEYCOMMIT` | `K` 0–31 |
| `H_ID` | ledger root 0–31, `nf_0` 32–63, `C_0` 64–95, ledger count 96–103 (the PR's) |

- **The core** is what a finalisation fixes and what Ratchet carries
  forward. Send, Receive, Ratchet and Genesis change it and draw a fresh
  blind. Exclude and Disprove do not touch it.
- **The excluded point** is all that Exclude and Disprove write, with the
  ledger state and the mode. They draw no blind: the commitment's only
  blind is the core's.
- **`x` and the mode** are Disprove's work inside one block (§6.3). The
  mode is `none`, `partial` (some entries of a block folded into `x`, all
  invalid) or `own` (`x` holds the account's own valid sigil and the
  invalid entries ahead of it). At `none`, `x` is read as `0`. The mode
  sits in the account record, not in `H_EXCL`, so that a transition that
  changes the core clears it when it seals, at no cost.
- The ledger record (`0x07`) is retired. `H_COINS` is unchanged.

### 3.2 The sigil

```
d = H_XI(nf, core, sigil-anchor root, sigil-anchor count)     (layout unchanged; CM := core)
t = the first 16 bytes of H_TAG(d, K)
```

- The Schnorr signature covers the core, the anchor and `t`, which with
  its key fix `(d, t)` (§10 item 14). The tag is 16 bytes wherever it
  appears: on the wire and in every hash (§11). A published sigil is 152
  bytes, with the anchor as its 8-byte count (§11.7).
- **The sigil anchor is consensus's alone.** It sets the blocks in which
  the sigil is admissible. No relation constrains it or reads it; the
  wallet picks it, normally its current account anchor.
- Two sigils of one account that differ only in the sigil anchor commit to
  the same core, so either finalises the same batch.

### 3.3 The prepare statement

| record | fields (bytes) |
| --- | --- |
| `H_AUTH` | `d` 0–31, `t` 32–47 (the PR's kind `0x43`) |
| `H_PREP` | auth 0–31, `R` 32–63, `N` 64–71, excl 72–103, form 104 |
| `H_FIN` | unchanged: `R` 0–31, publication root 32–63, `N` 64–71, publication count 72–79 |

- `R` at 32–63 and `N` at 64–71 are where they are today, so Receive's
  shared read of `N` and its selection of `R` are unchanged.
- `excl` is the account's own `H_EXCL` digest, copied. It tells the
  receiver where the owner's exclusion stops.
- `form` is `first` or `within`. At `first` the sigil is the first entry
  of its block. At `within` there were entries ahead of it in its block,
  and `excl`'s `x` is that block's whole segment (§5).

## 4. Consensus: the list

The window leaf gains a `head` field, the head of its key's list: the gap
record `H_GAP(key, next key, head)`, kind `0x04` as before, where the PR
has a new kind `0x44`. A received set's leaves keep `head` zero. The list
has two levels.

| record | fields (bytes) |
| --- | --- |
| `H_OCC`, one per block that has entries | previous head 0–31, segment `s` 32–63, block ordinal 64–71 |
| `H_ENT`, one per entry | `d` 0–31, `t` 32–47, rest 48–79 |
| `H_PUBL`, kind `0x46`, a published sigil's leaf in its block's sigil tree | `auth` 0–31, publisher 32–63, head 64–95 |

For a block with entries `e_1 … e_m` under one nullifier, in accepted order:

```
s    = H_ENT(e_1, H_ENT(e_2, … H_ENT(e_m, 0)))
head = H_OCC(previous head, s, n)
```

- **Across blocks** the newest block is at the head. The ordinal `n` is
  the block's index in the ledger.
- **Inside a block** the first accepted entry is outermost. Consensus knows
  the whole block when it seals it, so this is one pass.
- **Empty blocks add no link.**
- **The list is never rebuilt from the window's edge.** It grows while the
  nullifier stays in the window. When the nullifier has had no entry for
  `B` blocks its leaf is removed, and its next entry starts from the empty
  head `0`.
- Admission is the PR's: distinct `(d, t)` under one nullifier are all
  accepted, exact repeats are suppressed, and the MAC is not checked.

**The published leaf.** A published sigil's leaf in its block's sigil
tree is `H_PUBL(auth, publisher, head)`, where `auth = H_AUTH(d, t)` and
`head` is its nullifier's head after that block: the value the window
leaf holds after the block. Every sigil of one nullifier in one block
carries the same head. The leaf is formed when the block is sealed. It
does not hold the signature's nonce: a record holds 120 bytes, and
nothing reads the nonce from the leaf. A deposit's leaf stays
`H_SIGIL`, of another kind, and has no head.

The relations rely on three rules of consensus here (§8):

1. a published leaf carries the head of its own record's nullifier after
   its block;
2. that head is the window's: the block's segment linked onto the
   nullifier's live head, or onto the empty head after `B` blocks without
   an entry;
3. an entry's `d` is computed from the record's nullifier, core and
   anchor, and is never read from the wire.

**Differs from the PR:** the PR has one chain, newest entry first also
inside a block, rebuilt from the last `B` blocks at every block, with the
ordinal in each entry link.

## 5. The shared check: `next`

Run by Receive (prepared coin) and Ratchet. It replaces today's publication
block. Inputs: an opened `H_PREP` statement `(auth, excl)`; witness `d`,
`t`, the three records' fields, `rest`, a published leaf, the block leaf
and the paths.

1. Open `auth` to `(d, t)`. Open `d` to `(nf, core, ·)`. Open `excl` to
   `(q, anchor, x)`.
2. The publication block is the newest leaf of `ℓ_pub`, at ordinal `n`.
3. `anchor` is a prefix of `ℓ_pub`, and `h(anchor) < n ≤ h(anchor) + B`.
4. Open a published leaf (§4) under that block's sigil root and read its
   `head`. Its `auth` and publisher are not read.
5. `head = H_OCC(q, s, n)`, where
   - at form `first`, `s = H_ENT(d, t, rest)` with `rest` a free witness;
   - at form `within`, `s = x`.

At `first`, step 5 says the sigil is the first entry of its block and sits
directly on `q`. Entries after it in the block are hidden in `rest` and do
not matter. At `within`, the owner's account has already shown that `x` is
a segment that holds a valid sigil of this core behind invalid entries
only (§6.3); step 5 says that segment is block `n`'s and sits directly on
`q`. Step 3 says the list at `n` reaches back to where the owner's
exclusion stopped, on the real ledger (§8). Step 4 names no nullifier: the
head is the sigil's nullifier's because its list holds `d` (§8). An empty `q` is the usual case:
the sigil is the first entry of a fresh list.

At `within` the `d` in the statement need not be the published one: it is
a sigil of the same core and nullifier, and only those two are read.

Hashes: auth 1, `d` 1, excl 1, block 1, newest 16, prefix 32, leaf 1, path
8, entry 1, link 1 = **63** (the `XI` and sigil-tree publication before
the MAC change: 59). The two forms differ by one selection of 256 bits.
The window is not opened: a landing is an inclusion proof in its block,
which any holder of the block can serve.

## 6. Relations

`A` keeps arity 2 and class 256. Seven transitions still give `lg_t = 3`.
`P` keeps class 32.

| transition | hashes before | hashes | pool slots | rows |
| --- | --- | --- | --- | --- |
| Genesis | 5 | 7 | 2 | 122 |
| Exclude | 136 | 138 | 5 | 3,726 |
| Send | 33 | 35 | 3 | 2,004 |
| Ratchet | 93 | 97 | 2 | 1,478 |
| Receive | 159 | 163 | 3 | 3,079 |
| ReceiveDeposit | 132 | 132 | 3 | 2,428 |
| Disprove (new, `A` index 6) | — | 179 | 51 | 2,882 |
| Prepare (`P`) | 18 | 23 | 1 | 309 |

Measured by `tests::the_budgets_hold`. The row box is 4,085 and `A`'s
class has 255 slots for hashes and pool together.

### 6.1 Genesis

Builds the current key slot from `(nf_0, C_0)`, the ID with `C_0` in the
salt field, the core, and the excluded point `(q = 0, anchor = ℓ)`. Ledger
state `= ℓ`. The next slot is taken as its digest, as Ratchet takes its
new one: a digest that opens to nothing blocks only its owner.

### 6.2 Exclude

As today: three tiles under a target ledger `ℓ`, each at most `B` blocks
after the last. Per tile, with a running `q` that starts at the account's:

- **absent:** the leaf is a gap that holds `nf`. Set `q := 0`.
- **present:** the leaf's key is `nf`. Require `head = q`.

Output: anchor `:= ℓ`, ledger state `:= newer`, the running `q`. Core, `x`
and the mode are carried. Exclude opens no MAC key. The two modes of a
tile share the one leaf opening it already has.

### 6.3 Disprove (new)

Extends `q`, one block at a time, through `x`. It opens the account, the
current key slot and `K`. A step is one optional `own` operation and then
56 entry slots (`ENTRIES`), each of which may end its block. Within a
block the entries come last accepted first, as consensus hashed them.

| operation | requires | effect |
| --- | --- | --- |
| `own` | mode `none`; `t = H_TAG(d, K)`; `d` opens to the account's `nf` and core | `x := H_ENT(d, t, rest)`, `rest` a free witness; mode `:= own` |
| entry | `t_j ≠ H_TAG(d_j, K)` | `x := H_ENT(d_j, t_j, x)`; mode `none` becomes `partial` |
| end block | mode is not `own` | `q := H_OCC(q, x, n_j)`; `x := 0`; mode `:= none` |
| skip | — | — |

- **A block of spam** is folded from `x = 0` through all its entries and
  then ended, in one step or over several. A step that stops inside a
  block leaves the mode at `partial`.
- **The account's own block** starts with `own` at its published sigil,
  with `rest` the hash of whatever follows it in the block, and then takes
  the entries ahead of it. It is never ended: `x` becomes the block's
  segment and the mode stays `own` until Ratchet.
- **Only `own` may start from a value other than `0`,** and an `own`
  segment cannot be folded into `q`. Otherwise a valid sigil could be
  hidden in `rest` and counted as disproved.
- It opens no tree path: a `q` or `x` built from entries that are not on
  chain matches no head, so nothing needs authenticating here.
- Anchor, ledger state and core are unchanged.

A wallet facing spam alternates: Disprove up to the current head, then
Exclude over it.

Hashes: opens 6 (account, excl, core, keys, key slot, `K`), `own` 3 (`d`,
tag, entry), each slot 3 (tag, entry, link), seal 2: 179 at 56 slots. A
slot also takes about one pool slot (the inequality's selection and the
three selections of `x` and `q`) and 49 rows. The inequality is a halving
selection with no product (`gadget::differ`).

### 6.4 Prepare

For a prepared sigil (`f = false`):

1. Verify the account proof and open the account.
2. Require anchor `=` ledger state (today's check).
3. Open the current key slot to `(nf, C)` and `C` to `K`.
4. `d = H_XI(nf, core, sigil anchor)`, the sigil anchor a free witness.
5. `t = H_TAG(d, K)`.
6. Output `H_PREP(H_AUTH(d, t), R, N, excl, form)`, with `(R, N)` from the
   coins record, `excl` the account's digest, and `form = within` exactly
   when the account's mode is `own`.

The finalised branch (`f = true`) is unchanged: it states no tag, and step
3's opening of `C` to `K` is not required of it.

Prepare holds no memory of earlier runs. If a prepare proof goes stale, the
owner runs Disprove and Exclude and then Prepare again. With the same sigil
anchor it gives the same `d` and `t` and a newer `excl`. With another it
gives a different sigil, which is sound and useful only if the old one
expired unpublished.

### 6.5 Ratchet

1. Verify the account's own prepare proof (slot 1) and open its statement.
2. Run `next` (§5), which gives `ℓ_pub` and the opened `d`.
3. Open the core from `d`, then its keys and coins records.
4. Append `H_FIN(R, ℓ_pub, N)` to the finalisations; empty the pending tree.
5. Current keys `:=` next keys; next keys `:=` a new slot `(nf', C')`.
6. Output: a new core with a fresh blind; excluded point
   `(q = 0, anchor = ℓ_pub, x = 0)`; mode `none`; ledger state `= ℓ_pub`.

Ratchet opens no MAC key and has no path of its own for a contested sigil:
both statement forms go through `next`.

### 6.6 Receive, ReceiveDeposit, Send

- **Receive**, prepared coin: `next` in place of today's publication block.
  Finalised coin: unchanged. The vacuous filler is rebuilt for `next`.
- **ReceiveDeposit:** unchanged but for the account layout. The deposit
  account's commitment in `ξ_dep` is its core.
- **Send:** unchanged but for the account layout.
- **All three set the mode to `none`** when they seal the account. They
  change the core, and an `own` segment was checked against the core as it
  was.

## 7. Flows

**Uncontested.** Alice excludes to her anchor, prepares, signs, publishes.
`q` is empty and her sigil is the first entry. Bob completes alone. As
today.

**Spam before her sigil, in earlier blocks.** Bob's `next` fails, and his
wallet fails the payment: it deletes the coin, the proof and the sigil and
keeps a short record. Alice runs Disprove and Exclude past the spam, then
Prepare, and sends Bob the whole message again with the new proof for the
same sigil, which his wallet takes as a new arrival. If the sigil has
landed, that proof completes the coin; she can ratchet with it too.

**Spam ahead of her sigil in its own block.** Bob's `next` fails at form
`first`. Alice brings `q` up to the end of the block before, then runs
Disprove with `own` at her sigil and the entries ahead of it. Prepare now
gives the `within` form, which Bob and her own Ratchet accept.

**Spam after her sigil in its block.** No effect.

**The sigil expires unpublished.** The PR's retry rule: only then does the
wallet sign a new one.

## 8. Why it is sound (sketch)

**Invariant.** For a valid account: (a) from its last Ratchet, or Genesis,
through its anchor, every sigil under its current nullifier has an invalid
tag; (b) every entry hashed into its `q` since `q` was last empty has an
invalid tag; (c) at mode `partial`, `x` is a fold from `0` of entries with
invalid tags; (d) at mode `own`, `x` is a fold of entries with invalid
tags over one entry `(d, t)` with a valid tag, where `d` commits to the
account's current nullifier and current core.

(d) survives because only `own` sets that mode, from mode `none`; entries
only add invalid ones in front; and every transition that changes the core
or the keys resets the mode.

**Claim.** If `next` holds for a statement `(auth, R, N, excl, form)`, the
first sigil with a valid tag since the account's last Ratchet lies in
block `n` and commits to the core the statement's `(R, N)` came from.

- Up to the anchor: invariant (a). The anchor is a prefix of `ℓ_pub`, so
  that exclusion ran on the real ledger.
- The head `next` reads is the sigil's nullifier's. By rule 1 of §4 it is
  the head of some nullifier `nf'` after block `n`. It equals
  `H_OCC(q, s, n)` with `(d, t)` in `s` (outermost at `first`; inside `x`
  at `within`, by (d)), so `(d, t)` is an entry under `nf'`. By rule 3
  that entry's `d` was computed from `nf'`, and the statement's `d` opens
  to the account's nullifier, so `nf'` is that nullifier.
- After the anchor and before block `n`: `n ≤ h(anchor) + B`, so those
  blocks are in the window at `n` and their entries are in the list. The
  list below block `n`'s link is exactly `q`, and (b) covers it.
- In block `n`, form `first`: no entry is ahead of ours, since ours is
  outermost; Prepare checked its tag and its core.
- In block `n`, form `within`: the block's segment is `x`, and (d) says
  what `x` holds.

**What Prepare must bind, and the attack if it does not:**

| constraint | attack if dropped |
| --- | --- |
| `t = H_TAG(d, K)` | The owner publishes a sigil with a bad tag and prepares it; another branch of the account disproves it and finalises a second sigil. |
| `d` commits to the core | Two branches of the account prepare the same published sigil with different pending trees, or ratchet onto different next keys. |
| `excl` is the account's own | A branch claims an excluded point it never reached. |
| `form = within` only at mode `own` | A branch presents a `partial` segment, or one it made up, as holding its sigil. |

**What Disprove must enforce, and the attack if it does not:**

| rule | attack if dropped |
| --- | --- |
| an entry's tag is invalid | A valid sigil is counted as disproved and a later one finalises too. |
| a fold starts from `0` unless it starts with `own` | A valid sigil is hidden in the starting value. |
| `own`'s tag is valid | The owner's sigil with a bad tag is taken as the winner by one branch and disproved by another. |
| `own`'s `d` commits to the account's core | A branch with another core claims a sigil that finalised a different batch. |
| an `own` segment is never ended into `q` | Exclude walks past the account's own valid sigil. |
| Send, Receive and ReceiveDeposit reset the mode | The account changes its batch after `own` and prepares the new one against the old sigil. |

**What `next` must check beyond the hash, and the attack if it does not:**

| check | attack if dropped |
| --- | --- |
| `n ≤ h(anchor) + B` | A stale branch with an empty `q` waits until an earlier valid sigil has left the window and matches the restarted list. |
| anchor is a prefix of `ℓ_pub` | The same, with the branch excluded along a ledger that is not the real one. |

**What consensus must do for `next`, and the attack if it does not:**

| rule (§4) | attack if dropped |
| --- | --- |
| a leaf's head is its own nullifier's | A sigil behind a valid one is shown first by the head of another nullifier's list. |
| `d` is computed from the nullifier | The owner republishes `(d, t)` of a second sigil under another nullifier, where it is first on an empty head, and finalises twice. |
| a deposit's leaf is of another kind | A deposit's leaf is read as a landing. |

Each row has a named refusal in `morps-scsv`'s tests, but for those of
§10 item 2.

## 9. Changes asked of the PR's spec

1. **`H_XI`** commits to the core, not the whole account (§3.1, §3.2).
2. **Account commitment** split into core, excluded point and ledger state.
3. **Prepare:** the sigil anchor is a witness, and the statement carries
   the excluded point.
4. **`H_PREP`** laid out as §3.3.
5. **Publish:** the owner row and the sigil-tree opening go; it becomes
   `next`. "First raw occurrence after the anchor" becomes "next after the
   excluded point", in Coins, Confirmations and Bridge too.
6. **Ratchet** opens no MAC key and disproves nothing.
7. **Exclude:** the two tile modes of §6.2, and Disprove beside it.
8. **"Bounded continuation"** and continuation proofs are deleted.
9. **The list** as §4: two levels, oldest first inside a block, never
   rebuilt at the window's edge.
10. **Payment flow step 4:** a contested coin completes with a newer
    prepare proof for the same sigil; no Ratchet is needed first.
11. **Retention:** when a block leaves, the window is still rebuilt from
    the retained blocks, from their stored list heads: the heads are not
    recomputed. A node that reopens restores from a window snapshot.
12. **The sigil-tree leaf** of a published sigil carries its nullifier's
    head (§4), so a landing is proved by an inclusion proof in its block
    and not by the window as of that block.

Unchanged from the PR: the keys and their commitments, the tag and
admission. Where the code departs from the PR on the Schnorr message, the
receipts and the service key is in §10 items 14 and 18.

## 10. Open, and not checked

1. **Two histories are run.** The worked history has one contested
   block each for Alice and Bob. The contested history
   (`morps_scsv::testing::contested`, a network of window 3) is proved
   with real proofs, 18 steps: 112 entries in three blocks disproved in
   two steps, one ending inside a block and one at a block's end; an
   exclusion past them; the sigil's own block folded from the sigil in two
   steps, 58 entries ahead of it and a valid sigil of another core after
   it; the `within` statement taken by a receipt and by a ratchet; and a
   second account whose list leaves the window and restarts, which
   disproves, excludes over the live list and its absence, and ratchets.
   Run at the relation alone, not proved: one block of 55, 56, 57, 112 and
   113 entries, and a block ended by a slot with no entry.
2. **The attack tables of §8 are tested but for the rules of consensus.**
   A false fold is refused downstream, since Disprove reads no ledger: at
   Exclude (`exclude.absent`) for an entry skipped, two reordered, a wrong
   ordinal, a block ended early, ended twice or left open, and another
   list's entries; at Ratchet (`ratchet.publication`) for the same in the
   sigil's own block, a later sigil left out of `rest`, a statement at a
   leaf of another block of its nullifier, and a statement whose anchor is
   more than `B` before a restarted list (taken by a network whose window
   reaches it, so the bound alone refuses it). The mode reset is run at
   Send, Receive and ReceiveDeposit. All of these are at the relation;
   none is a forged proof. Not tested: the three rules of consensus, which
   are the ledger's to test.
3. **A sigil that lands while the mode is `partial`.** *Decided:* the
   wallet finishes the block it was folding before it uses `own`, and it
   never folds a block that is not sealed (`Wallet::contest_step`).
4. **Unpriced spam.** A Disprove step takes 56 entries. The PR sets no
   fee, so a full block of 65,535 entries under one nullifier is about
   1,170 steps. *Decided:* accepted for now, and the step stays at 56
   entries. Future work: a price on an entry under a nullifier.
5. **The account cannot Receive while a sigil is live.** Receive changes the
   core.
6. **Wallet protocol.** *Decided:* there is no message for a receiver
   asking the owner to extend. The owner's wallet watches the chain and,
   only when its sigil is not first on `q`, disproves, excludes and prepares
   the same sigil again (`Wallet::contest`). An uncontested payment
   completes at the receiver from the first prepare proof with the sender
   offline (`an_uncontested_payment_completes_at_the_receiver_without_the_sender`).
   The `morps-scsv` coin file (`coin.rs`) carries the new statement (the
   `AUTH` and `EXCL` payloads, 128 B each, so 256 B more); the wallet's
   own coin encoding is not counted here. A receiver whose coin's sigil
   landed but whose prepare proof does not complete against it fails the
   payment and keeps only its identifier, address and amount, so a sender
   cannot make a receiver store payment data without limit. The sender
   sends the whole message again after a re-prepare. A coin handed over by
   file or download is not sent again by the wallet.
   The bridge follows the same rule (`pending_outcome`,
   `a_coin_landed_behind_another_entry_is_rejected_until_prepared_again`):
   such a claim is settled `rejected` with the reason `LANDED_BEHIND`, the
   old handoff sent again is refused, and the sender's newer prepare proof
   for the same sigil replaces it, keeps the claim's deadline and is then
   settled and paid. A double spend ends rejected too. The bridge's claim
   log is append-only, so the rejected claim's record and its handoff stay
   in the log; nothing more is stored for a re-send. Whether to delete the
   record is not decided. An unlanded sigil, a landing the ledger cannot
   make and missing expiry evidence still wait.
7. **Removing a leaf from the window tree** when a nullifier leaves. The
   test ledger rebuilds the window from the live nullifiers at each block;
   it does not model how consensus removes a leaf, and the relations do
   not read a leaf's position.
8. **The other documents.** `shielded-csv-relations.md`,
   `shielded-csv.md`, `shielded-csv-compatibility.md`,
   `shielded-csv-family.md`, `shielded-csv-implementation.md` and
   `wallet-integration.md` describe the layout before this change, and
   each says so at its head. They are not rewritten.
9. **The single-key benchmark** (`morps-scsv-s2`) takes Disprove as an
   eighth transition, so its class is `lg_t = 4`. Its worked history is
   proved and verified there; its key file is 4,873,746 B. No prover time
   or memory was measured for this layout.
10. **Lean** is untouched and does not know this layout.
11. **Inherited from the PR:** a validator that accepts a sigil outside the
    age rule blocks the account; the Schnorr key schedule should be hardened
    derivation; the 128-bit seed bounds the post-quantum margin. The
    leanXMSS sizes (18-byte message hash, 21-byte randomizer, 18-byte
    parameter, 31-byte tweak hash) meet the authors' lower bounds at height
    32, radix 256 and 20 chains, recomputed by `sizes_meet_the_security_bounds` (`shielded_csv_core::xmss`);
    their proof, and the bound for several service keys at once, were not
    reviewed.
12. **Expiry of an unlanded sigil under spam** (found by the wallet's
    tests; *decided*, and built natively as `vrpc::candidate_expiry` with
    one verifier for the payee, the bridge and the sender's own dead
    sigil). A payee
    drops a pending coin when its sigil `(d, t)` can no longer land. Before
    this change the evidence was "the nullifier is absent from every block
    the sigil was admissible in". Spam under the nullifier puts it in those
    blocks, so that evidence never exists and the coin stays undecided.
    The evidence, checked natively, for a sigil whose anchor's newest
    block is `a` and whose last admissible block is `D`, at any block `m`
    with `D ≤ m ≤ a + B`:
    - the window leaf for `nf` under `m`'s window root is a gap; or
    - it is present with head `H`, and walking back from `H` link by link
      (`H_OCC` preimages) gives blocks with ordinals in `(a, m]`, strictly
      decreasing, and ends at the empty head or at one link whose ordinal
      is at or before `a`, shown by its preimage. Every block in `(a, D]`
      is given entry by entry and none equals `(d, t)`; a block in
      `(D, m]` is given by its segment digest alone.

    Why this is enough:
    - Exact repeats are suppressed at admission, so an absent entry was
      not accepted.
    - `m ≤ a + B`, so no `B` blocks without entries fit between a block of
      `(a, D]` and `m`: an entry landed there is still in the list at `m`,
      and a gap at `m` means there was none.
    - The links from `H` are fixed by the hash, so the blocks after `a`
      are exactly those walked. No window at `a` is opened.
    - A sigil cannot land after `D`, so a block in `(D, m]` need not be
      opened.

    Cost: one leaf opening and at most one link preimage, one hash a
    block with entries and one a spam entry in `(a, D]`, so it is as
    exposed to unpriced spam as Disprove (item 4).

    Limits:
    - The evidence exists once the tip reaches `D`. A pruned node serves
      it from its tip while the tip is in `[D, a + B]`, for a gap or a
      list begun after `a`
      (`a_pruned_vrpc_serves_expiry_while_its_tip_is_within_a_window_of_the_anchor`);
      that is `B − A + 1` tips, one when `A = B`. After that an archive
      serves it. How much nodes retain, and who runs an archive, is not
      decided.
    - A finalised statement has no entry `(d, t)`, and its expiry is the
      rule from before this change.
    - A coin whose sigil landed but whose completion fails at `next` is
      failed by the wallet and rejected by the bridge (item 6).
13. **The wallet's list search assumes the admissible range is at most
    `B`.** With a longer range a list can restart inside it; the wallet
    then matches the restarted part against an empty `q`, skips a block it
    has not disproved, and Exclude refuses. Not reachable at valid network
    parameters: `shielded-csv-core` refuses a network whose anchor age exceeds
    its window (`Consensus::check_bounds`, and a compile-time assertion on
    the defaults, `crates/core/src/parameters.rs`). *Decided:* that bound
    is the rule, and the wallet is not made restart-aware. Tied to item 7.
14. **The Schnorr message is not the PR's.** The sigil signs the message
    it signed before this change with the tag added,
    `H(0x06 ‖ core ‖ anchor ‖ t)`, not the PR's `H_SIGN_V2`. With
    the 16-byte tag and the anchor as its count a published sigil is 152
    bytes (§11.7). The validator signs roots, blocks and its receipts
    with the service key (item 18; consensus version 27). Not built: the
    PR's bundle encoding, the L1 publisher's receipts and bundle signature
    in the service-key form (its receipt is still BIP340), and the bridge
    acknowledgement. The wallet keeps one blind an account.
15. **Two copies of one wallet.** *Decided:* both copies' sigils are
    admitted, since their tags differ. An entry ahead of the wallet's own
    sigil whose tag verifies under its own MAC key is another copy's: the
    wallet reports that another copy spent the state, which is final, and
    does not try to Disprove it, which the relation would refuse
    (`a_copy_behind_another_copys_sigil_is_told_it_was_spent_and_disproves_nothing`).
    Any other entry is spam. The losing copy is where it was before this
    change: it goes on from the other copy's keyfile or a backup.
16. **Finding where a sigil landed** is one request by nullifier and
    pair, `GET /landing/{nullifier}/{d}/{t}/{after}`, on the vRPC and the
    archive. The answer is the leaf, its path and the block: an inclusion
    proof, which needs the block and not the window as of it. The bridge
    searches its retained blocks only, so an archival bridge whose landing
    block has left them waits for the payee's completed proof
    (`a_later_occurrence_leaves_a_pruned_claim_recoverable`). Exclusion
    tiles, the sender's side, are window proofs and are fetched from the
    vRPC only.
17. **The record pins cover part of the wallet's encoding.**
    `the_records_are_pinned` (`morps-scsv`) holds one record of each kind;
    the adapter compares the wallet's core and account digests with the
    relations at only a few steps of its histories, and its coin record
    never directly.
18. **The validator's service key covers part of the tree**
    (*decided*). The PR says computing the public root "requires all
    $2^{32}$ leaves". Here a key is a seed and an active range of whole
    bottom subtrees ($2^{16}$ leaves each), written by `shielded_csv node keygen
    --leaves START END`; the top tree's other nodes are filled in, as
    leanSig's `key_gen` does at the revision the PR pins. The public key
    and the signature keep the PR's format and verify the same way
    (`shielded_csv_core::xmss`; [`consensus.md`](consensus.md), "The validator
    key"). A leaf outside the range can never sign. The range is split
    among roots, blocks and receipts, so receipts running out does not
    stop the other two. Under validator sequencing the key cannot be
    replaced, so the active range is the network's lifetime in signatures.
    Not done: nothing gives failover instances disjoint ranges, and a key
    whose leaf stores were lost cannot tell which leaves it has used.
19. **A published leaf from another block of the same nullifier** is
    refused by the link: its head carries another ordinal (the contested
    history's forgery `another block`, item 2).

## 11. The 16-byte tag

**What is built.** `t` is the first 16 bytes of `H_TAG(d, K)`: bytes 0 to
15 of the SHA3-256 output, in the order the hash gives them. `K`, its
commitment `C = H_KEYCOMMIT(K)` and `d` stay 32 bytes. The relations in
`morps-scsv` are built this way; the ledger, the wire and the wallet
follow on the wallet side. This section is the argument for it.

**Status of each statement.** Nothing in this section is a proof. *Read*
means read from the code, *argued* means reasoning over what was read, and
*assumed* means taken on trust.

**A test vector** (`tests::the_tag_is_pinned`): `d` is 32 bytes of `0x11`
and `K` 32 bytes of `0x22`.

```
H_TAG(d, K) = 618bc1dd1b42fa90b090a84753cb14380c06091d78e6ab4bc56ddc26c3dcf4c4
t           = 618bc1dd1b42fa90b090a84753cb1438
```

### 11.1 Where the relations use the tag (read)

| place | what it does with `t` |
| --- | --- |
| Prepare (`transition::prepare`) | computes `t` from `d` and the key opened from `C`, and puts it in `H_AUTH(d, t)` |
| Disprove, each entry (`transition::disprove`, `gadget::differ`) | requires the entry's `t` to differ from the first 16 bytes of `H_TAG(d, K)` in at least one bit |
| Disprove, `own` | requires the own sigil's `t` to equal them |
| `next`, the list, the leaf (`gadget::entry`, `H_ENT`, `H_AUTH`, `H_PUBL`) | hash `t` as data, always beside the 32-byte `d` |

Every tag check is against the key the account's commitment opens to. No
relation compares two tags to each other, looks anything up by `t`, or
reads `t` without `d`.

### 11.2 What is assumed

1. `H_TAG(·, K)` cut to 16 bytes is a pseudorandom function for a secret,
   uniformly random `K`. It is one SHA3-256 call over one block, so this is
   the usual random-oracle assumption on SHA3.
2. `H_KEYCOMMIT` is collision resistant, so an account has one `K`.
3. `K` does not leave the wallet. The only way to learn whether a guessed
   tag is valid is to publish it and watch the owner, one guess an entry.
4. Consensus admits an entry only on the ledger, and suppresses exact
   repeats of a pair `(d, t)` (§4).

### 11.3 Someone without the key (argued)

A guessed pair `(d', t')` is valid with probability `2^-128`, whatever
`d'` is and however many of the owner's real pairs have been seen
(assumption 1). There is no way to test a guess off the ledger
(assumption 3), so `Q` guesses succeed with probability at most
`Q · 2^-128`, where every guess is an accepted sigil that takes block
space. For `Q = 2^40` entries, far more than the ledger can hold, that is
`2^-88`. Guesses against different accounts do not add up to a birthday
attack: each is against one account's key.

- **Spam an entry that Disprove cannot disprove.** This is what a lucky
  guess buys. The owner cannot fold the entry as invalid, and cannot claim
  it as `own` unless its `d'` commits to the owner's core, in which case
  it is harmless. The account is blocked at that nullifier: it cannot
  exclude past the entry or ratchet. No funds move, because finalising
  needs a prepare proof over the account, which the attacker does not
  have. With a 32-byte tag the same attack exists at `2^-256` a guess.
- **Make the owner's own sigil disprovable.** Not possible at any tag
  length: whether `(d, t)` is valid is fixed by `d`, `t` and the committed
  key. Publishing the owner's `d` with another tag is a different, invalid
  entry, which the owner disproves like any spam.
- **A quantum attacker** gains nothing on guessing, because there is
  nothing to query in superposition: a guess is a published entry. What
  can be searched offline is `K`, from published pairs or from `C` if it
  is disclosed. That is about `2^128` evaluations for a 256-bit key at any
  tag length. This is what keeping `K` and `C` at 32 bytes buys; a 16-byte
  key would fall to `2^64`.

### 11.4 The owner, who has the key (argued)

The soundness of §8 is against an owner who tries to finalise two cores
under one nullifier. It rests on one fact about the tag: for a committed
key, each pair `(d, t)` is either valid or invalid, never both. Cutting
the tag keeps that. A branch cannot prepare a sigil another branch can
disprove, since Prepare and `own` require equality with the same 16 bytes
that Disprove requires a difference from.

- **A collision in `t`.** The owner can find two digests with the same
  16-byte tag in about `2^64` work. It buys nothing: both entries are
  valid, they are different pairs because `d` differs, and nothing
  identifies a sigil by `t` alone (§11.1). The repeat rule is on the pair.
- **`H_AUTH(d, t)` in the statement, the leaf and the receipt** stays a
  32-byte digest of a fixed layout. Its collision resistance does not
  depend on the length of `t`.
- **Two keys for one account** would let a branch call a valid entry
  invalid. That needs a collision in `H_KEYCOMMIT` (assumption 2), about
  `2^128` work classically. It is unchanged.
- **A badly chosen `K`** breaks assumption 1 for that account only. The
  owner gains nothing from it, since validity is still a fixed function of
  the pair; they only make their own tags guessable.

So no step relies on collision resistance of `t`. Every use is either
unforgeability without the key (§11.3) or the fixed valid-or-invalid
answer under the committed key.

### 11.5 The tag is a 16-byte value everywhere (read, and argued)

The tag's slot is 16 bytes in `H_AUTH` and `H_ENT`, and `rest` follows it
directly: no record has bytes after the tag that could be anything but
the next field. The native type is 16 bytes (`object::Tag`), so no path in
the relations can carry 32. This matters: if a longer tag were accepted
anywhere and only its first 16 bytes compared, one valid tag would have
many encodings and a valid sigil could be published again as a different
pair. The wire, the node's records, the routes and the wallet's messages
must hold the same rule; that is the wallet side's.

### 11.6 Not covered

- A formal proof. The argument is by inspection of the uses in §11.1.
- The wallet, the node and the bridge. Whether any lookup, index or
  de-duplication there is keyed by `t` without `d` has to be checked in
  that code; `GET /landing` (§10 item 16) takes the pair.
- Half-aggregation and the Schnorr signature. The tag is part of the
  signed message at either length, and no argument here relies on the
  signature.

### 11.7 Sizes

A published sigil alone is 152 bytes:

| bytes | field |
| --- | --- |
| 0–31 | key |
| 32–63 | core |
| 64–71 | anchor count `N`, little-endian |
| 72–135 | signature (nonce, response) |
| 136–151 | tag `t` |

A group is `N` (8 bytes, little-endian), a one-byte count, then per sigil
its nullifier, core, nonce and `t`: a 9-byte header.

The anchor on the wire is its count alone. `d` and the signed message
still hold the anchor root, which the verifier reads from its own ledger
at `N`, so no relation changed for it. The wire is the wallet side's
(`crates/core`); the sizes here are from its format, not measured here.

| published sigil | bytes |
| --- | --- |
| 32-byte tag, anchor as root and count | 192 |
| 32-byte tag, anchor as count | 168 |
| 16-byte tag, anchor as count | 152 |

### 11.8 What the relation change moved (measured)

- **Fields:** `auth::T` is bytes 32–47; `ent::T` is 32–47 and `ent::REST`
  48–79. No other record carries `t`: `H_PREP` and `H_PUBL` hold the
  32-byte `H_AUTH` digest. The coin file's fields are whole 128-byte
  payloads in the same order, so its layout did not move; its `AUTH`
  payload has the new layout inside.
- **Rows** (`tests::the_budgets_hold`): Disprove 2,941 → 2,882 and its
  pool slots 58 → 51; a fold slot 48 → 46 rows. Ratchet 1,477 → 1,478 and
  Receive 3,078 → 3,079: one row more each. Both open the prepared
  proof's `auth` record with `t` as a free input, which states no row;
  bytes 48–63, once the tag's second half, are now unnamed and pinned to
  zero, a whole 128-bit element and so one packed row. Naming those bytes
  as a free input gives Ratchet 1,477 again (checked once, not kept: it
  is a line of code for one row, and it names bytes the layout has no
  field for). Where `t` is set, not
  read (`ent`, Prepare's `auth`), the pin replaces a row of the binding
  and nothing moves. Hash counts did not change.
- **Pins, all moved by the layout:** the `auth`, `ent`, `publ` and `prep`
  record pins; both relations' rows; the family key. Proof sizes on
  `{A, P}` did not move (107,746 and 95,586 B). The single-key
  benchmark's key file is 4,805,954 B (was 4,873,746), and its proof
  files are now of two sizes, 108,245 and 109,237 B, where all were
  109,237.
- **Not done here:** the ledger's `H_ENT` and `H_AUTH`, the wire, the
  wallet adapter and the consensus version, which follow on the wallet
  side; Lean.
