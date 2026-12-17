# Shielded CSV: making the repository and the application agree

> **Before the MAC change.** This document describes the relations before
> MAC-authenticated sigils. The account's layout, the seventh transition
> (Disprove), the `next` check and the published leaf are in
> [`shielded-csv-sigil-mac.md`](shielded-csv-sigil-mac.md), which is the
> current design where the two differ.

**Status:** the `morps-scsv` side (§3, §4, §6) is built; the shielded_csv
side (§5) and the shared evidence (§7) are not started. It names every change
needed so that `idealgroup/shielded_csv` at `32c55b9` (2026-11-15,
`CONSENSUS_VERSION = 11`) and the MORPS application in `morps-scsv` (built on
`morps_snark::recursion::app`) describe the same protocol. When the
shielded_csv stubs are replaced by MORPS proofs, every digest the wallet and
consensus compute must then be one a transition can open.

**Rule of the proposal: change shielded_csv as little as possible.** A
mismatch is closed in `morps-scsv` whenever the circuit can absorb it within
its budget. The budget is 127 application hashes per transition, and rows are
cheap. shielded_csv changes only where the circuit cannot follow it, either
because the hash is not provable or because a structure has a data-dependent
or over-budget shape. §2 gives the side chosen for each mismatch and why.
§5 lists the shielded_csv changes crate by crate, in that repository's layout.
§6 lists the `morps-scsv` changes.

**Relation to the other documents.** [`shielded-csv.md`](shielded-csv.md) and
[`shielded-csv-implementation.md`](shielded-csv-implementation.md) were
written against spec `ad8fc94` (2026-11-09). In the 170 commits since then,
shielded_csv gained:
- `PrepareSigil`;
- recipient-completed coin proofs (`PendingCoin`, 4bb4ac7);
- withdrawals and the bridge;
- validator sequencing.

This document supersedes the parts of those two that conflict with master.
It lists the owner decisions it would reverse in §8, and they need sign-off
before anything is built.

The permutation and pool counts of §4 are the ones `morps-scsv`'s tests
assert. Sizes in §4.10 are counted on the built rows.

---

## 1. Ground rules

### 1.1 The proven hash

The only arithmetized hash stays the one PR 69 proves:

$$ \mathsf{H}(m) = \mathrm{SHA3\text{-}256}(m \,\Vert\, \mathtt{0x14}), \qquad |m| = 128 . $$

Every object a transition opens is a 128-byte payload under `H`, laid out in
§3. A node of every tree is $$ \mathsf{H}(c_0 \Vert c_1 \Vert c_2 \Vert c_3) $$.
`H` is FIPS-202 SHA3-256 of a 129-byte string: one Keccak-f block,
`m ‖ 0x14 ‖ 0x06 ‖ 0^5 ‖ 0x80`. shielded_csv can compute it with the
`keccak::f1600` it already depends on, so no new dependency is needed.

### 1.2 Hashes outside the proofs keep their format

`shielded_csv_core::hash::hash_bytes` (the overwrite duplex) stays for every digest
that no transition opens:
- seed derivations: salt, address blinds, BIP32 entropy, contact, backup,
  cipher and faucet keys;
- the sigil signing message, the receipt and the bundle message;
- the withdrawal key and acknowledgement;
- the courier, backup and publisher ids.

Moving these would change every seed-to-key derivation, so a restored seed
would no longer find its old backup. No proof gains anything from the move.

**One exception: the withdrawal commitment.** It moves to SHA3 (§3.9). A
single-block `hash_bytes` input coincides with `H` on a set of inputs. For a
127-byte `d`, the duplex absorbs `0x10 ‖ 127_le64 ‖ d`, which is exactly 136
bytes. If `d` ends in `0x14 0x06 0^5 0x80` that is an `H` block, so

$$ \mathsf{hash\_bytes}(d) = \mathsf{H}(\mathtt{0x10} \Vert \mathtt{127}_{\mathrm{le64}} \Vert d[0..119)) . $$

This was checked numerically against the `hash.rs` known answers. The only
value that some party opens under both functions is a coin's `recipient`:
`Receive` opens it as an address, and the bridge opens it as a withdrawal
commitment. A coin whose recipient opened both ways could be both credited
and withdrawn.

Reaching that needs about 96 bits of grinding on the attacker's own account
ID, and the script would then not be a standard type. That is still below
128 bits, and moving the one function costs nothing anywhere else.

`hash_pair` and `KeccakSmtHasher` are deleted with the MMR, the sigil CBMT
and both SMTs (§2, rows 2–6).

### 1.3 One key per consensus

The application's rows fix:
- the window `B`;
- the tree depths;
- `MAX_MONEY`;
- the empty-tree constants.

So a MORPS key belongs to one `parameters::Consensus`, and the key hash plays
the role of `CONSENSUS_VERSION`. Today a verifier supplies `B` to every
relation (shielded_csv `docs/relations.md`). Under proofs it selects the key
instead. Tests that run `B = 200` need their own key.

---

## 2. Decisions

One row per mismatch. **SC** is a shielded_csv change and **MS** a
`morps-scsv` change.

| # | mismatch | side | why |
| --- | --- | --- | --- |
| 1 | Hash: duplex `hash_bytes`/`hash_pair` | **SC**, in-circuit objects only (§1.2) | Not provable. `H` is the only class. |
| 2 | Ledger: binary MMR, root `hash_bytes(0x0d ‖ count ‖ bag)` | **SC** | A peak count is the popcount of `N`, so the shape is data-dependent. A binary prefix proof plus bagging is over 128 permutations. Use the fixed-depth 4-ary tree of `shielded-csv.md` §3. |
| 3 | Window: SMT over `key_of(pk)`, depth 256 | **SC** | 256 permutations per tile. Use a sorted gap tree (`shielded-csv.md` §4.3). |
| 4 | Sigil tree: `merkle_cbt`, shape depends on the count | **SC** | Use a fixed-depth 4-ary tree, leaves in today's accepted order. |
| 5 | Received coins: SMT over `key_of(id)` | **SC** | 256 permutations. Use the indexed Merkle tree (`shielded-csv.md` §7.1). |
| 6 | Sent coins: MMR plus `finalised_index` | **SC** | MMR append is data-dependent. The account holds a pending tree of the coins sent since its last finalisation, and a history tree with one leaf a finalisation (§3.4). `finalised_index` goes: every pending coin is unfinalised, and the history counts the rest. |
| 7 | Nullifier: the BIP340 x-only key itself; the circuit uses a 16-byte `nf = H(pk)[0..16)` | **both** | The nullifier is a 32-byte digest of a verification key, `nf = H_nf(vk)`, computed outside the proofs (§3.5). The signature scheme is a black box to every relation. With `H_nf = key_of` and BIP340 the sigil's wire format is unchanged. A 256-bit comparison costs rows, not permutations. |
| 8 | Ledger references: shielded_csv stores a 32-byte `StateRoot`; the circuit stores `(N, root)` | **SC** | Every proven object holds a ledger reference as the pair `(root, N)`, as built. Opening `StateRoot = H_LEDGER(root ‖ N)` in circuit costs a permutation a reference, and the finalising `Exclude` has none to spare (§4.11). The 32-byte digest stays what a validator signs and a sigil carries on the wire; `AccountState` keeps the pair, and consensus opens a sigil's anchor to the pair when it builds the leaf. No transition hashes `H_LEDGER`. |
| 9 | Recipient-completed coin proofs (`PrepareSigil`, `PendingCoin`); the circuit's `CoinProof` needs the sender's post-ratchet state | **MS** | Withdrawals, offline senders and fees depend on this flow. `Exclude` with its finalise bit set outputs the prepared statement, and `CoinProof`'s child is that statement (§4). There is no `Prepare` transition. |
| 10 | Exclusion: shielded_csv checks a tile list in `prepare_sigil`; the circuit folds tiles into `exclEnd` in the account | **both** | The tile list has no bound, and a circuit has a fixed shape. `Exclude` is an account transition that checks `k` tiles and moves the account's `anchor` to their endpoint (§4.2). Its last run also names the sigil (§4.4). The anchor changes meaning (§3.3), no account gains a field for it, the built `exclEnd` goes, and the key has 7 transitions in 8 slots. |
| 11 | Send: shielded_csv appends one coin at a time; the circuit has one 64-slot `BatchSend` per epoch | **MS** | `Send` appends an aligned batch of 16 coins to the pending tree, an unused slot holding a zero-value coin, which the spec permits (§4.3). A payment of more than 16 coins is more than one `Send`. |
| 12 | Standalone `update_ledger_state` (the wallet calls it); the circuit folds it into `Exclude` | **SC** | No transition needs a ledger move of its own: `Exclude`, `Receive` and `Ratchet` each move `ledger_state`, and moving it alone only puts it ahead of the anchor. The wallet's call becomes `Exclude`. |
| 13 | Coin ID: shielded_csv derives `coin_identifier` and enforces it in `outgoing_coin`; the circuit leaves it free with bit 255 as the domain; the spec has `coinID = H_send(coinTag)` | **both, to the spec** | The circuit derives `H_SEND(tag)` / `H_DEP(tag)`, one permutation in the coin proof, and drops the top-bit rule. shielded_csv keeps `coin_identifier` as the wallet's way to choose the **tag**, stops enforcing it in the relation, and keys the received set by `H_SEND(tag)`, which today is `key_of(identifier)`. |
| 14 | `MAX_MONEY = 21·10^14` against `2^51 − 1` | **MS** | One constant comparison per range check, about 51 AND rows. shielded_csv keeps its constant. |
| 15 | Sigil leaf: `hash_bytes(nf ‖ cm ‖ sig ‖ publisher)`, 160 B | **SC** layout | It must fit 128 bytes and must carry the anchor, so that `ξ.anchor = ℓ_t` (spec PrepareSigil constraint 5) is checked in circuit. The key and the signature enter the leaf as one digest `sd` that consensus computes and no proof constrains: a prepared statement names `(nf, cm, anchor)` and not the signature (§3.5). |
| 16 | `cm(σ)`: one flat 256-byte `hash_bytes` | **SC** layout | Over 128 bytes. Use a node over three records and the same 16-byte blind (§3.3). |
| 17 | Account ID and address | **SC** hash only | Same fields; `H` replaces `hash_bytes` (§3.2). |
| 18 | Integer order of keys | **MS** | The circuit compares 32-byte keys in byte-lexicographic order, which only relabels bits. Consensus sorts `[u8; 32]` by its natural `Ord`. |
| 19 | Public statement: the spec exposes `cm` and `ledgerState`; the stub exposes `anchor`, `sent_root`, `finalised_index` | **SC**, spec text and stub | An account proof's state is `cm` only (`shielded-csv.md` §10.5). Nobody but the owner consumes an account proof, and its next step opens `cm`. Exposing `ledgerState` would cost a permutation and a second statement shape per step. A coin proof exposes the spec's statement, `R` and `N` included (§3.4). Open for sign-off (§8). |
| 20 | Deposits: the spec's `P_dep` hash-to-curve and deposit account; the built circuit has `nf_dep` and a deposit tree | **both** | The deposit nullifier is `H_DEPNF(ℓ)`, a hash under its own kind. With row 7 no curve point and no counter are needed: a signed sigil can claim it only with a `vk` whose `H_nf` lands on that value. The circuit rebuilds the spec's `Σ_dep` (§4.8). shielded_csv has no deposits yet. |
| 21 | `mint` has no relation | **open** (§8) | Every proved state is a transition, so minted value has no proof. |
| 22 | First exclusion tile: the spec's constraint 6 asks `h_1 < h(anchor) + B`; the circuit accepts `h_1 ≤ h(anchor) + B` | **MS**, a relaxation of the spec | The server's tiles are spaced exactly `B`, and a step's anchor is the last tile of the step before, so the spec's bound refuses the next tile by one block and every later step repeats a tile. The anchor's own block needs no cover (§4.2). The spec's bound is the stricter, so shielded_csv may keep it; the relaxation is not yet raised there. |

Rows 2–6 and 15–16 are the unavoidable consensus and format work on the
shielded_csv side. Rows 7, 10 and 20 change what its account state holds.
Every other mismatch is absorbed by the circuit.

---

## 3. Objects

Layouts are byte offsets into the 128-byte payload. Bytes not listed are
zero. "kind" is bytes 120–127, holding `shielded-csv.md` §1.3's kind word
(`"SCSV"`, version, kind byte). Integers are little-endian `u64`. Digests sit
at offsets that are multiples of 32. New kind bytes are marked *new*.

### 3.1 Ledger (`shielded_csv_core::ledger`)

**Block leaf** (`H_BLOCK`, kind `0x02`), one per L2 block at its ordinal:

| bytes | field | today (`history_leaf`) |
| --- | --- | --- |
| 0–31 | `smt_root`: the window gap-tree root after the block | same field, new tree |
| 32–63 | `sigil_root` | same field, new tree |
| 64–71 | `height` (the `u32` widened) | `height u32` |

**The index is the ordinal**, the position among L2 blocks
(`BlockCommitment::ordinal`), not the DA height. `B` and `A` count ordinals.

**Ledger tree:** 4-ary, depth `D_L = 16`, leaves `[0, N)`, empty positions
`Z_0 = 0^32`.

**`StateRoot`** (`H_LEDGER`, kind `0x01`): `root` at 0–31, `N` at 32–39. It
stays the 32-byte value the validator signs and a sigil carries as its
anchor. It is never opened in circuit: a proven object holds the pair
`(root, N)`, written `ℓ` below, with `h(ℓ) = N − 1` (row 8). Each network's genesis `StateRoot` is the tree holding its
genesis leaf `H_BLOCK(W_∅ ‖ net ‖ 0)`, the network's identity `net` in the
`sigil_root` slot (`shielded-csv.md` §3.1). No relation reads it as a
constant.

**Proofs.**
- `MmrInclusionProof` becomes a path: the index and three siblings per level.
- `MmrConsistencyProof` becomes a prefix proof (`shielded-csv.md` §3.4):
  the old and new slots per level, with shared left siblings.
- `BlockCommitment::verify_tip` is `newest` (§3.5 there).

**A ledger reference is taken as given.** No relation shows that a pair
`(root, N)` is the real ledger, or that the newer side of a `prefix` holds
exactly `N` blocks: the accumulator is assumed built correctly. Whoever
accepts a proof checks its ledger reference against consensus outside the
proof: consensus for a sigil's anchor, a wallet for a coin's publication
root before `Receive`, and the bridge. A false reference mints nothing; it
strands the account that took it.

### 3.2 Account ID and address (`shielded_csv_core::resource::id`)

| object | bytes | field | today |
| --- | --- | --- | --- |
| ID `H_ID` (`0x08`) | 0–31 | `ledger_accumulator`, the root of `ℓ` | `0x01 ‖ ledger ‖ pk ‖ salt` |
| | 32–63 | first nullifier `nf_0` | |
| | 64–95 | `salt` | |
| | 96–103 | the count of `ℓ` | |
| address `H_ADDRESS` (`0x09`) | 0–31 | `identity` | `0x04 ‖ identity ‖ blind` |
| | 32–63 | `blind` | |

The field order is today's. `Address` changes only its hash call, and
`IDSeed::identity` also takes the first key's digest in place of the key. Salt, blinds and keys are derived as today (§1.2).

### 3.3 State commitment (`shielded_csv_core::state::account`)

$$ \mathsf{cm}(\sigma) = \mathsf{H}_{\mathtt{ACCOUNT}}(\mathsf{keys} \Vert \mathsf{ledger} \Vert \mathsf{coins} \Vert \mathsf{blind}) $$

| record | bytes | field | `AccountState` field |
| --- | --- | --- | --- |
| account `0x05` | 0–31 | keys digest | |
| | 32–63 | ledger digest | |
| | 64–95 | coins digest | |
| | 96–111 | `blind` (`u128`, as today) | `commit(blind)` |
| keys `0x06` | 0–31 | `identity` | `identity` |
| | 32–63 | `nf_cur` | `pubkey`, now its digest |
| | 64–95 | `nf_next` | `nullifier_pubkey`, now its digest |
| ledger `0x07` | 0–31 | `ledger_state` root | `ledger_state` (a `StateRoot`) |
| | 32–63 | `anchor` root | `anchor` (a `StateRoot`) |
| | 64–95 | history root | new (§3.4) |
| | 96–103 | `ledger_state` count | |
| | 104–111 | `anchor` count | |
| | 112–119 | history count `F` | replaces `finalised_index` |
| coins `0x0E` | 0–31 | received root | `received` |
| | 32–63 | pending root `R` | `sent`, the coins since the last finalisation |
| | 64–71 | `balance` | `balance` |
| | 72–79 | received count `n` | new: the IMT's next free index |
| | 80–87 | pending count `N` | `sent_count()` less `finalised_index` |

A record holds 120 bytes before its kind word. The history sits in the
ledger record because `Ratchet` rewrites that record anyway and `Send` never
opens it.

`AccountState` changes in these fields:
- `ledger_state` and `anchor` become pairs `(root, N)` (row 8);
- `received` becomes `(root, n)`;
- `sent` (`MmrPeaks`) and `finalised_index` become the pending `(R, N)` and
  the history `(root, F)`;
- `pubkey` and `nullifier_pubkey` become the digests `nf_cur` and `nf_next`.
  The wallet keeps the keys beside the state, derived from the seed as now.

**The anchor changes meaning.** In the spec, `anchor` is the ledger root of
the account's last finalisation, and only `Ratchet` changes it. Here it is
the ledger root through which `nf_cur` is proven unpublished since that
finalisation: `Ratchet` sets it to the publication root, and `Exclude` moves
it forward over blocks it has proven free of `nf_cur` (§4.2). The invariant
every valid account holds is:

> `nf_cur` is absent from every block after the account's last finalisation
> up to and including `h(anchor)`, and `anchor` is a prefix of `ledger_state`.

The anchor stays private. It no longer names the block of the previous
finalisation once `Exclude` has moved it.

**Fields and objects this removes.**
- `exclEnd` in the built ledger record: the anchor's height is that counter.
- Any exclusion statement (`EXCL`) and its kind: exclusion is never a proof
  of its own.
- `prepare_sigil` as a relation of its own, with its exclusion argument and
  its history proof `π_state`: the last `Exclude` names the sigil (§4.4).
- `Ratchet`'s history proof `π_hist` (§4.6).
- `finalisedIndex` (§3.4).

`AccountState::hash()` feeds only the wallet's tag derivation (§3.4). It
stays a `hash_bytes` and is not in circuit.

### 3.4 Coins (`shielded_csv_core::claim::coin`)

| object | bytes | field | today |
| --- | --- | --- | --- |
| outgoing leaf `H_OUT_COIN` (`0x0A`) | 0–31 | `tag` | `identifier`, same offset |
| | 32–63 | `recipient` | same |
| | 64–71 | `amount` | same |
| coin ID `H_SEND` (`0x11` *new*) / `H_DEP` (`0x12` *new*) | 0–31 | `tag` | `key_of(identifier)` |
| coin body `H_COIN` (`0x18` *new*) | 0–31 | `coinID` | received leaf `identifier ‖ recipient ‖ amount ‖ anchor` |
| | 32–63 | `recipient` | |
| | 64–95 | `anchor` root, the publication root | |
| | 96–103 | `amount` | |
| | 104–111 | `anchor` count | |
| coin statement `H_COIN_STMT` (`0x0D`) | 0–31 | coin body | |
| | 32–63 | sender's root `R` | |
| | 64–71 | sender's count `N` | |

**Tag.** The wallet keeps computing `coin_identifier(state_hash, index,
recipient, amount)` and uses it as the tag. The relation stops checking it,
because the spec leaves the tag to the sender. A recipient keys the coin by
`coinID = H_SEND(tag)`.

**Coin statement.** This is the public state of a coin proof, the spec's six
fields. They do not fit one payload, so the statement is two hashes: the body
holds the four fields `Receive` reads, and the statement adds the sender's
root `R` and count `N`. `Receive` opens both and reads only the body.

**Fillers.** An unused coin slot holds amount 0, recipient `0^32` and tag
`0^32`. No address hashes to zero, so a filler is never received.

**Pending tree:** 4-ary, depth `D_P = 6` (4,096 coins a finalisation).
Leaves `[0, N)` are the outgoing leaves sent since the last finalisation, in
sending order. `N` is a multiple of 16, because `Send` appends whole batches
(§4.3). Empty is `(Z_{D_P}, 0)`, and `Ratchet` resets the tree to it.

**History tree:** 4-ary, depth `D_H = 12` (2^24 finalisations). `Ratchet`
appends one leaf at index `F`:

| object | bytes | field |
| --- | --- | --- |
| finalisation `H_FIN` (`0x17` *new*) | 0–31 | `R`, the pending root the sigil finalised |
| | 32–63 | the root of `ℓ_pub`, the publication root |
| | 64–71 | `N`, that batch's count |
| | 72–79 | the count of `ℓ_pub` |

So the account commits to every coin it sent and to the root each batch was
finalised under: the history is a tree of the finalised coin trees. No transition of §4 reads the history. It is
kept for relations not designed here: re-proving an old coin under a later
sigil, and rewinding an account to a finalisation after a fork (§8).

The spec keeps one `sentCoins` list and a watermark `finalisedIndex`. The
pending tree is that list above the watermark, and the history holds the
part below it, one batch a leaf.

**Received tree:** a gap tree (§3.6) of depth `D_R = 12`, grown by a proven
insert in arrival order (`shielded-csv.md` §7.1). Its leaf is the gap leaf
`(key, next)`. No relation reads a received coin's value, so the leaf carries
none. The empty set is the sentinel leaf alone, `n = 1`. The wallet already
keeps `received_coins` in order, which is what rebuilds the root.

### 3.5 Nullifier and sigil (`shielded_csv_core::claim::sigil`)

**Nullifier.** For any signature scheme `(Gen, Sign, Verify)`:

$$ \mathsf{nf} = \mathsf{H}_{\mathsf{nf}}(vk) $$

a 32-byte digest computed outside the proofs, so `vk` may have any length. No
relation verifies a signature or names one. The scheme must be unforgeable
under chosen messages, and not one-time: a wallet signs a replacement sigil
with the same key when an anchor expires. BIP340 with `H_nf = key_of` is the
first instance.

A sigil on the wire is `(vk, cm, anchor, sig)`. Consensus computes `nf` from
`vk`, verifies `sig` over `(cm, anchor)`, and keys the uniqueness window by
`nf`.

| object | bytes | field |
| --- | --- | --- |
| sigil digest `H_XI` (`0x13` *new*) | 0–31 | `nf` |
| | 32–63 | `cm` |
| | 64–95 | `anchor` root |
| | 96–103 | `anchor` count |
| sigil leaf `H_SIGIL` (`0x03`) | 0–31 | sigil digest `ξd` |
| | 32–63 | `sd = hash_bytes(vk ‖ sig)`, computed by consensus |
| | 64–95 | `publisher` |

The leaf binds the whole of today's `inclusion_leaf` plus the anchor. Because
the anchor is in `ξd`, the finalising `Exclude` sets `ξ.anchor = ℓ_t` in
circuit. The leaf
costs two permutations instead of one.

**A proof names the sigil by `ξd` alone.** The spec's prepared statement and
publication proof carry "the exact sigil", signature included. Here they
carry `(nf, cm, anchor)`, and a proof that opens a leaf takes `sd` and
`publisher` as free witness. Two sigils with the same `ξd` are the same
finalisation of the same state, consensus admits one of them per nullifier
window, and only the key's holder can sign either. Naming the signature would
add a permutation, require a strongly unforgeable scheme, and let anyone who
re-randomises a signature and publishes it first force the sender to prove
its last step again. Receipts and bundles still sign over `ξ.sig` outside the
proofs.

**Deposit sigil.** Its nullifier is

$$ \mathsf{nf}_{\mathsf{dep}} = \mathsf{H}_{\mathtt{DEPNF}}(\ell) $$

under its own kind (`0x16` *new*), the root of `ℓ` at 0–31 and its count at
32–39, with `sd` and `publisher` zero. There is
no key and no signature.

### 3.6 Gap tree (`shielded_csv_core::ledger`, replacing `smt`)

One structure serves the uniqueness window and an account's received set.
The gap leaf `H_GAP` (`0x04`) is `key` at 0–31 and `next` at 32–63. Keys are
32-byte digests, ordered byte-lexicographically, with sentinels `0^32` and
`1^256`. The tree is 4-ary and indexed: an insert of `x` rewrites the low
leaf `(k, next)` to `(k, x)` and appends `(x, next)` at the count `n`. `x`
is absent when one leaf opens with `key < x < next`, at an index the
prover names. The two uses differ only in who inserts:

| use | depth | how it changes |
| --- | --- | --- |
| window, keyed by `nf` | `D_W = 15` | consensus inserts each block's nullifiers in arrival order (the retained blocks oldest first, each block's in accepted order); no proof inserts |
| received set, keyed by `coinID` | `D_R = 12` | a proven insert at the coins record's `n` |

Consensus refuses the two sentinel keys, and a window that would exceed
`4^{D_W} − 2` keys. `D_W = 15` is the wallet's consensus format (D364): a
window of `B` blocks of up to 4^8 sigils needs depth $$ 8 + \log_4 B $$, so
15 admits `B` up to 16,384. It costs five permutations a tile more than
depth 10: `Exclude` is 136 hashes in `A`'s class of 256
(`shielded-csv-relations.md` §4).

### 3.7 Prepared sigil statement (`shielded_csv_core::relations`)

| statement | bytes | field | today |
| --- | --- | --- | --- |
| `H_PREP` (`0x14` *new*) | 0–31 | sigil digest `ξd`; `ℓ_t` is its anchor | `PreparedSigil { sigil, end }` |
| | 32–63 | pending root `R` | `sent_root` |
| | 64–71 | pending count `N` | `sent_count` |

`PREP` is the spec's statement `(ξ, ℓ_t, R, N)` without `ξ.sig` (§3.5). `end_ordinal` is `ℓ_t`'s
`N − 1`, read by opening it. There is no exclusion statement: exclusion is
the account's anchor (§3.3).

### 3.8 Kinds needed for soundness

One key serves account, coin and prepared proofs. A child state is therefore
opened as exactly one of:
- `ACCOUNT` (`0x05`);
- `COIN_STMT` (`0x0D`);
- `PREP` (`0x14`).

The kind word keeps them apart (`shielded-csv.md` §1.3). The other kinds are
hygiene.

### 3.9 Withdrawal commitment (`shielded_csv_core::claim::withdrawal`)

$$ w = \mathrm{SHA3\text{-}256}(\mathtt{0x0e} \Vert \mathrm{len}(s)_{\mathrm{le16}} \Vert s \Vert r \Vert \mathtt{0x15}) . $$

The preimage is today's, followed by an out-of-circuit tag byte. No input of
`H` (129 bytes ending in `0x14`) is a string of this form. MORPS registers
`0x15` as reserved for application hashes that are never proven
(`hash-function.md` §5). The withdrawal key and acknowledgement stay
`hash_bytes`.

---

## 4. Transitions

Seven transitions. Each is one generic function under `Cs`
(`shielded-csv-implementation.md` §3).

| transition | children | spec | output | permutations | pool slots |
| --- | --- | --- | --- | --- | --- |
| Genesis | — | Genesis | `cm` | 5 | 2 |
| Send | account | Send outgoing coin, ×16 | `cm` | 33 | 3 |
| Exclude | account | `Π_excl` as an account transition; Prepare sigil | `cm` or `PREP` | 124 | 3 |
| Ratchet | `PREP` | Ratchet | `cm` | 93 | 1 |
| CoinProof | `PREP` | Coin proof, case 4a | coin statement | 70 | 1 |
| Receive | account, coin | Receive | `cm` | 93 | 1 |
| DepositCoin | — | Coin proof, case 4b | coin statement | 43 | 2 |

**A payment.**
1. The sender runs `Send` with the payment's coins, more than once for more
   than 16.
2. The sender runs `Exclude` to move its anchor to the tip. A dormant
   account runs it more than once. The last run has its finalise bit set and
   outputs the prepared statement (§4.4).
3. The sender signs the sigil that statement names, hands each payee the
   proof and their coin, and publishes. It may then go offline.
4. Once the sigil is in a block, each payee runs `CoinProof` then `Receive`.
5. The sender runs `Ratchet` before its next step.

`CoinProof` and `Ratchet` both take the finalising `Exclude` proof and do not
depend on each other. `Ratchet` needs the account's opening, so only the
sender can run it. `CoinProof` needs none of it.

### 4.1 Genesis

`id = H_ID(ℓ ‖ nf_0 ‖ salt)`. The keys record is `(id, nf_0, nf_1)` and the
ledger record is `(ℓ, ℓ)` with the empty history `(Z_{D_H}, 0)`. The coins
record is:
- the received root of the sentinel alone, `n = 1`;
- the empty pending tree `(Z_{D_P}, 0)`;
- balance 0.

Outputs `cm`. This is `genesis.rs` with the digests of the keys. The ID
binds the starting root and the first nullifier, so one identity has one
starting state: a second genesis under the same ID has the same `nf_0` and
the same first anchor, and the first publication of `nf_0` after `ℓ` excludes
the other (the spec's genesis soundness note).

`Genesis` and `DepositCoin` build their account through one function, which
takes the keys, the root and the coins record.

### 4.2 Exclude

Child: the account. It opens `cm`, keys and ledger, and takes a ledger root
`ℓ` as witness. With `a = h(anchor)`:

1. `ℓ` and `ledger_state` are on one chain: a witness bit orders them as
   `(older, newer)` and one `prefix(older, newer)` runs.
2. Each of `k = 3` tile slots holds an ordinal `h_j` and that block's leaf:
   - `path(blockLeaf, h_j) = ℓ.root`;
   - `nf_cur` is absent from `blockLeaf.smt_root` (§3.6).
3. The tiles cover every block after the anchor through `ℓ`. With
   `h_0 = a`:
   - `0 ≤ h_j − h_{j−1} ≤ B` for each slot, so a repeated tile pads a slot;
   - `h_k = h(ℓ)`.
4. `anchor := ℓ` and `ledger_state := newer`.

It outputs the new `cm`, or the prepared statement when its finalise bit is
set (§4.4).

**Why the anchor may move.** A tile at `h` shows `nf_cur` unpublished in
`(h − B, h]`. Suppose `nf_cur` was published in block `p > a`. Every tile
with `p ≤ h < p + B` then fails, so tiles reaching past `p` need one below
`p` followed by one at or above `p + B`, more than `B` apart, which step 3
refuses; the anchor's own height `a` stands as the tile below `p` for the
first slot. No chain of steps moves an anchor past a publication of its key,
which is what the spec's single list proves. The invariant of §3.3 holds by
induction from `Ratchet`.

**Why no `prefix(anchor, ℓ)` runs.** The step from "unpublished through the
old anchor" to "unpublished through `ℓ`" needs the old anchor in `ℓ`'s
history. The invariant `anchor ≼ ledger_state` gives it with the one prefix
proof of step 1:
- if `ℓ` extends `ledger_state`, then `anchor ≼ ledger_state ≼ ℓ`;
- if `ℓ` is a prefix of `ledger_state`, both are prefixes of one root, and
  step 3 gives `h(anchor) ≤ h(ℓ)`, so `anchor ≼ ℓ`, because a root commits
  to its count.

Step 4 keeps the invariant. `Genesis` and `Ratchet` set the two equal,
`Receive` moves `ledger_state` to an extension of itself, and `Send` touches
neither.

**Intermediate roots.** A dormant account steps through roots `ℓ` that no
validator signed. Each is a prefix of the next, and the last is the sigil's
anchor, which consensus checks to be a ledger prefix. So every one is real
history by the time a sigil is admitted. An account stepped along a ledger
that is not the real one can never publish.

**The first tile may sit a whole window after the anchor.** The spec's
constraint 6 asks `h_1 < a + B`, which puts the anchor's own block inside
the first window. Here that block needs no cover, and the bound is `B`:
- Let `a*` be the anchor's height when `nf_cur` became the current key, at
  `Genesis` or `Ratchet`. Every sigil a descendant state prepares has its
  anchor `t ≥ a*`, since `Exclude` only moves the anchor forward, and is
  published at `n > t` (§4.5, step 3). So no such sigil lies in block `a*`.
- Two states that differ share an ancestor, and at the last one they share
  the current key and `a*`. Each must publish that key after `a*`, at
  `n_1 < n_2`. The tiles and consensus's window show the second one's key
  absent from `(a*, n_2)`, which holds `n_1`. So one of the two never
  finalises, whatever block `a*` holds.

Steps therefore chain on tiles spaced exactly `B`, with no tile repeated at
a boundary. The spec's bound is the stricter one, so a list it accepts is
accepted here.

This is the spec's `Π_excl`, supplied in pieces. shielded_csv checks the same
tiles as one list inside `prepare_sigil`; here the client folds them into its
own account, three a step. A dormant span of `T` blocks takes `⌈T/B⌉` tiles,
`⌈T/(3B)⌉` steps (`shielded-csv.md` §9.2).

Each tile costs `D_L + D_W + 2 = 33`; the whole is in §4.4.

### 4.3 Send

Child: the account. Opens `cm` and coins, with `N` a multiple of 16. For each
of 16 coin slots:
- `amount ≤ MAX_MONEY` and `balance ≥ amount`, then `balance −= amount`;
- the leaf is `H_OUT_COIN(tag ‖ recipient ‖ amount)`.

The 16 leaves are hashed into one subtree of height 2, five nodes. That
subtree replaces the empty `Z_2` at position `N / 16` of the pending tree: an
`update` over the `D_P − 2 = 4` levels above it. Then `N += 16`, with
`N ≤ 4^{D_P}`.

An unused slot holds a filler (§3.4). The tag is free. This is
`outgoing_coin.rs` sixteen times, without the identifier check. Cost
`4 + 16 + 5 + 2(D_P − 2) = 33`, against 25 a coin for sixteen separate
appends.

`Send` touches no key, no ledger field and no history. Its coins are leaves
of a private tree until a sigil over the account's commitment is published.

### 4.4 Finalising: the last Exclude

`Exclude` takes a witness bit. With the bit set it also runs the spec's
PrepareSigil on the state `σ'` it has just built, with `ℓ_t = ℓ`:
- constraint 6: `ℓ = newer`, so `anchor = ledger_state = ℓ_t` after step 4.
  The tiles of this run and the runs before it are the exclusion proof.
- constraint 2 holds by construction: the sigil's anchor is the account's own
  `ledger_state`.
- constraints 3–5: `ξd = H_XI(nf_cur ‖ cm' ‖ ℓ_t)`.

It then outputs `PREP(ξd ‖ R ‖ N)`, with `R`, `N` read from the coins record,
in place of `cm'`. The output is one more hash, whose payload is `cm'`'s when
the bit is clear and the statement's when it is set.

**The bit is public through the output's kind.** `cm'` is an `ACCOUNT` digest
and the statement a `PREP` digest (§3.8), so a consumer that opens its child
as one refuses the other:
- `Send`, `Receive` and `Exclude` take only a run with the bit clear;
- `Ratchet` and `CoinProof` take only a run with the bit set, as does a payee
  handed the proof before publication.

No signature enters, so the wallet may sign before or after it proves.

**Straight after `Ratchet`** the anchor is already the ledger state. A
finalising run with `ℓ = anchor` and three tiles at `h(anchor)` passes step 3,
so the spec's `m ≥ 1` holds in every case.

**A retry** after a missed window starts from the account proof before the
finalising run: `Exclude` again to the new tip, with the bit set. The coins
are already in the account.

Cost `40 + 28k`: the coins record, `H_XI` and the output hash are three more
than §4.2, paid by every run because the shape is fixed. At `k = 3` that is
124, the whole of the class (§4.11).

### 4.5 The publication check

`Ratchet`, `CoinProof` and `DepositCoin` run one gadget, the spec's
`verifySigil`, on a sigil digest `ξd` with anchor `ℓ_t`:
1. Open the sigil leaf `(ξd, sd, publisher)` under a block's `sigil_root`.
   `sd` and `publisher` are witness.
2. That block is `newest` under the publication root `ℓ_pub`, at ordinal `n`.
3. `prefix(ℓ_t, ℓ_pub)` and `1 ≤ n − t ≤ B`.

### 4.6 Ratchet

Child: `PREP`. It runs §4.5, then opens `σ'` through `ξd.cm`, its three
records and the blind, and checks `ξd.nf = nf_cur`. It sets:
- `nf_cur := nf_next`, and `nf_next` fresh from witness;
- `anchor := ledger_state := ℓ_pub`;
- the history gains the leaf `H_FIN(R ‖ ℓ_pub ‖ N)` at index `F`, with `R`,
  `N` the pending tree of `σ'`, by an `update` from `Z_0`, and `F += 1`;
- the pending tree is reset to `(Z_{D_P}, 0)`.

`ℓ_pub` is determined: §4.5 makes the sigil's block the newest under it.

The spec's `π_hist` (`σ'.ledger_state ≼ ℓ_pub`) is step 3 of §4.5, because
`σ'.ledger_state` is `ℓ_t`. This is `ratchet.rs` / `check_advance`. Cost
`68 + 2 D_H + 1 = 93`.

### 4.7 CoinProof

Child: `PREP`. It runs §4.5, then:
1. `path(H_OUT_COIN(..), i) = R` and `i < N`.
2. `coinID = H_SEND(tag)`.

It outputs `H_COIN_STMT(H_COIN(coinID ‖ recipient ‖ ℓ_pub ‖ amount) ‖ R ‖ N)`. This is
`CoinProof::prove`, which the payee runs from a `PendingCoin`. It needs no
sender state. The path has `D_P = 6` levels.

### 4.8 DepositCoin

The spec's case 4b. No child. It rebuilds the deposit account `Σ_dep` through
`Genesis`'s function (§4.1), from:
- `nf_dep = H_DEPNF(ℓ)` and `id = H_ID(ℓ ‖ nf_dep ‖ salt_dep)`;
- the records, with the block's deposit coins as the pending tree `(R, N)`;
- `salt_dep`, `nf_next` and the blind, all zero.

Consensus builds `Σ_dep` with the same constants.

It then runs steps 1 and 2 of §4.5 on `ξd = H_XI(nf_dep ‖ cm(Σ_dep) ‖ ℓ)`,
opens the coin at `i < N` under `R`, and sets `coinID = H_DEP(tag)`. Step 3
does not run: consensus builds the deposit sigil itself, so its leaf in a
block fixes `ℓ`, and there is no window to check. This replaces the built
`nf_dep` tree and `cm_dep` with the spec's own objects. A block holds at most
`4^{D_P}` deposit coins.

It stays a transition of its own. Folding it into `CoinProof` behind a bit
would need a child read that a bit can disable, which `Cs` does not have, and
would save no slot (§4.11).

### 4.9 Receive

Children: the account and a coin proof. It:
1. Opens the `COIN_STMT` and its body.
2. Checks `recipient = H_ADDRESS(identity ‖ blind)`.
3. Inserts `coinID` into the received tree (§3.6), which costs 51.
4. Merges ledgers: a witness bit orders the account's root and the coin's
   anchor as `(older, newer)`, one `prefix(older, newer)` runs, and
   `ledger_state := newer`. Prefix is reflexive, so this accepts the spec's
   three cases.
5. Sets `balance + amount ≤ MAX_MONEY`.

`anchor` carries over. A receive that moves `ledger_state` past it means the
next finalising `Exclude` must reach the new `ledger_state`. This is `incoming_coin.rs`. Its trial order of two consistency proofs becomes
the wallet's choice of the bit.

### 4.10 Repeated structure

The built application's entries are 89 templates up to relabelling, and its
size was set by how gadgets were written, not by what they prove
([`history/app-prover-cost.md`](history/app-prover-cost.md), decision D246).
The relations above are written to keep that structure.

| gadget | used by | stored entries each | rows each |
| --- | --- | --- | --- |
| `prefix`, 16 levels | Exclude, Ratchet, CoinProof, Receive | ~1,900 | ~520 |
| `update`, 12 levels (the history append) | Ratchet | ~1,300 | ~300 |
| `update`, 4 levels (the batch append) | Send | ~430 *modelled* | ~100 *modelled* |
| `path`, per level | tiles, §4.5, CoinProof, DepositCoin | ~40 | 9 |
| `newest` | §4.5 | ~1,800 | ~210 |
| gap absence, 256-bit keys | Exclude ×3, Receive | ~3,600 *modelled* | ~610 *modelled* |
| 51-bit `sub`, and `le` against `MAX_MONEY` | Send ×16, Receive | ~350 | 51 |

The per-gadget figures were measured on the application before these
relations; those marked *modelled* were scaled from them, and none was
recounted on the built rows.

**Rules for the build.**
- **One function a gadget.** §4.5, `update`, gap absence and the account
  builder each exist once. `Send`'s sixteen slots are one coin body.
- **Whole elements.** Every record copy and digest equality is a
  `Transition::equal` of whole 128-bit elements, which packs to one entry.
  Fields that change together share a 16-byte element of their record.
- **Fillers, not selection.** A coin slot has no conditional row.
- **The same hash slots for the same gadget in every transition.** `Ratchet`
  and `CoinProof` hold `PREP`, `H_XI` and §4.5 at the same slots.
  `DepositCoin` cannot: its `ξd` needs the deposit account's hashes first. Nothing reads this today; a later repeat
  template or shared block needs it.

**Size.** The SC consumer's file, which holds the application's rows as the
prover stores them, is 1,769,664 bytes. The rows' bit form, which only key
generation walks, has 1,146,868 entries in 10,742 rows. `Exclude` is the
largest block, 3,566 rows, and `lg_rows` is 12. The stored entries were counted by a model of the folding
and not read from the file: about 74,000, of which `Exclude` has 23,000,
`Send` 15,000 and `Receive` 12,000.

### 4.11 Shape of the key

Seven transitions sit in the 8 slots of `lg_t = 3`, as built, with one slot
spare. Four would be needed to halve the box.

A step has 128 slots: its hashes, its pool slots of 1,024 bits, and one
selector slot. `Exclude`'s pool is three slots with 32-byte keys, so it has
124 hashes. The finalising
`Exclude` uses all of them:

| part | permutations |
| --- | --- |
| open the account, keys and ledger records | 3 |
| `prefix` | 32 |
| three tiles, 28 each | 84 |
| the new ledger record and `cm'` | 2 |
| the coins record, `H_XI`, `H_PREP` | 3 |

With ledger references held as digests it would open three more, 127, which
does not fit (row 8).

---

## 5. Changes to shielded_csv

These follow its `AGENTS.md` map. The repository's rule applies: any change
to a preimage, a format or a relation bumps `CONSENSUS_VERSION`
(`crates/core/src/parameters.rs`), from 11 to 12, and carries compatibility
reasoning and regression evidence.

### 5.1 `shielded-csv-core`

**`hash.rs`**
- Add:
  - `sha3_256(&[u8]) -> Digest` on `keccak::f1600`;
  - `h(&[u8; 128])`;
  - `node(&[Digest; 4])`;
  - the kind word.
- Keep `hash_bytes` and document it as the out-of-circuit hash.
- Delete `hash_pair` and `KeccakSmtHasher`.
- Known answers: `h(0^128) = 7503f2cf…dfa`, plus one per object kind,
  computed against Python's `hashlib`.
- Rewrite the module header, which says the duplex is what MORPS proves.

**`ledger/`** carries the consensus work:
- `mmr.rs` → a fixed-depth 4-ary tree module, one type serving the ledger,
  the pending tree and the history, with:
  - `append`;
  - `path` / `verify_path_at`;
  - `prefix` / `verify_prefix`;
  - `newest`;
  - the counted root `StateRoot`, kept beside its pair `(root, N)`.
  `MmrPeaks` becomes `(root, N)` plus the wallet-side list.
- `smt.rs` and `compact_store.rs` → an indexed gap tree for the window
  (inserts in arrival order) and for the received set. `CompiledNonInclusionProof` becomes a gap leaf and its path.
- `block_tree.rs` → a fixed-depth 4-ary sigil tree in accepted order.
- `mod.rs`:
  - `history_leaf` → `H_BLOCK`;
  - `BlockCommitment::history_proof` → a path;
  - `StateRoot::genesis` re-pinned;
  - `RangeNonInclusion` keeps its shape, with each tile's block opened under
    the range's root;
  - two new ingest refusals: a block over `4^{D_S}` sigils (2^16), and a window
    over `4^{D_W} − 1` keys;
  - `SIDECAR_FORMAT` bumped.
- `snapshots.rs`: snapshot files hold the gap tree's sorted keys instead of
  SMT branches.
- `state.rs`, `store.rs`, `sigil_log.rs`, `batch.rs`: follow the new roots.
  The batch and bundle encodings are unchanged.

**`claim/`**
- `sigil/mod.rs`: `inclusion_leaf` becomes §3.5's two hashes. The signing
  message, receipt and bundle message are unchanged.
- `coin.rs`:
  - `outgoing_leaf` → `H_OUT_COIN`;
  - `received_leaf` → the coin statement;
  - add `coin_id(tag) = H_SEND(tag)`;
  - `coin_identifier` stays as the tag generator.
- `withdrawal.rs`: the commitment as in §3.9.

**`resource/id.rs`**: `identity` and `Address` hash with `H` (§3.2). The
pinned derivations test keeps salt, blinds and keys, and re-pins identity and
address.

**`state/account/account_state.rs`**: `commit` as in §3.3; `received`, `sent`,
`finalised_index` and the two keys change as in §3.3; `anchor` takes its new
meaning; `receive` and `send` use the new trees, and `send` takes a batch.

**`relations/`** keeps each checker and changes only what it checks:
- `state_transition/genesis.rs`: the new ID and the empty roots.
- `state_transition/outgoing_coin.rs`: drop the `coin_identifier` check.
  Append a batch of 16 to the pending tree.
- `state_transition/incoming_coin.rs`:
  - absence and insert through the indexed tree, keyed by
    `H_SEND(tag)`;
  - an explicit direction in place of trying both consistency proofs.
- `state_transition/ratchet.rs`, `mod.rs`: `check_advance` appends the
  finalisation to the history and resets the pending tree (§4.6). It may
  keep the `Σ.ledger_state ≼ ℓ_pub` check, since it is implied.
- `state_transition/update_ledger_state.rs` and `exclusion.rs` become one
  state transition `exclude(state, ℓ, tiles)` that moves `anchor` (§4.2), in
  place of a range checked in one piece.
- `prepare_sigil.rs`: becomes the finalising case of `exclude` (§4.4), in
  place of a `RangeNonInclusion` argument and a history proof.
  `PreparedSigil` and `check_publication` compare `(nullifier, cm, anchor)`,
  not `sig`.
- `publication.rs`: unchanged rules over the new proof types.
- `coin.rs`: `CoinProof` carries `coin_id`. `credited()` yields the coin
  statement.
- `AccountValidityProof` exposes only `cm` (row 19). The wallet's and
  bridge's reads of `proof.anchor` (`crates/wallet/src/service.rs`,
  `crates/node/src/bridge.rs`) read `CoinProof::anchor` instead, which is the
  same value.

**`vrpc/`, `archive/`**: the response types keep their names and carry the
new proofs. There is no new endpoint.

**`parameters.rs`**: `CONSENSUS_VERSION = 12`, and the depths `D_L`, `D_S`,
`D_W`, `D_P`, `D_H`, `D_R` as consensus constants. `MAX_MONEY` is unchanged (row 14).

**`Cargo.toml`**: remove `ckb-merkle-mountain-range`, `sparse-merkle-tree`
(and with it the unused `blake2b-rs`) and `merkle-cbt`.

### 5.2 `shielded-csv-wallet`

`wallet.rs`:
- `KEYFILE_FORMAT` bumped.
- The keyfile keeps the sent and received lists, and the received list in
  insertion order, which rebuilds the indexed tree. The sent list is cut by
  finalisation, with each one's `ℓ_pub`, which rebuilds the history.
- `Wallet::build`'s root check runs over the new trees.
- `receive_proof` passes the merge direction.

`service.rs`: before it signs, the wallet runs `exclude` on its state until
its anchor is the tip, the last run finalising, where today it passes the
range to `prepare_sigil`. It sends in batches of 16 and fills unused slots
with fillers (§3.4).

### 5.3 `shielded-csv-node`, `shielded-csv-cli`, `shielded-csv-wallet-wasm`, `web/`

- No change of their own beyond following the core types.
- Regenerate the fixtures `pending-current.json` and the current pending
  fixture (`scripts/regenerate-pending-fixture.py`).
- The publisher's batch ids and the courier's ids are `hash_bytes` and stay.
- Nothing in `web/`, `load/` or `deploy/` computes a protocol hash.

### 5.4 Documents

- `docs/spec.md`, only where this changes the protocol:
  - the ledger accumulator is a counted fixed-depth tree, not an MMR;
  - the window is an indexed gap tree, built in arrival order;
  - `sentCoins` is a pending tree and a history of finalisations,
    `finalisedIndex` goes, and `receivedCoins` is an indexed tree;
  - the account proof exposes `cm` only;
  - an account, a sigil digest and a coin hold a ledger reference as
    `(root, N)`, not as its 32-byte digest;
  - the nullifier is `H_nf(vk)` for a black-box signature scheme, the genesis
    ID binds `nf_0`, and the deposit nullifier is `H_DEPNF(ℓ)`;
  - `anchor` is the root through which the publication key is proven
    unpublished; `Exclude` is a state transition that moves it, so "only
    `Ratchet` changes `anchor`" and the genesis soundness note are restated
    as the invariant of §3.3;
  - `PrepareSigil` is the last step of the exclusion, with
    `anchor = ledgerState = ℓ_t`, and is not a relation of its own;
  - `Send` appends 16 coins;
  - "the exact sigil" in `PrepareSigil`, `verifySigil` and the publication
    proof becomes the sigil's `(nullifier, cm, anchor)`;
  - there is no standalone "Update ledger state";
  - an indexed insert replaces "the same path that established
    non-inclusion";
  - the tree capacities are consensus limits.
- `docs/protocol.md`: the Hashing section and every layout.
- `docs/consensus.md`: the accumulators, snapshots and capacities.
- `docs/relations.md` and `docs/status.md`: the coin-ID row closes; the proof
  boundary names the MORPS key.
- `CONTRIBUTING.md`: the hash test row says "SHA3 vectors" instead of "MORPS
  vectors".

### 5.5 Order of work

Each step is one PR with its own version bump and passes the repository's
three checks:
1. `hash.rs` and every in-circuit layout over the existing structures, with
   the known answers.
2. The ledger tree, replacing the history MMR.
3. The window gap tree and the sigil tree.
4. The account's pending tree, history and received indexed tree, `commit`,
   and the coin ID.
5. The withdrawal commitment and the documents.

Step 1 alone does not make anything provable. Steps 2–4 do, and each is
checked against `morps-scsv`'s native trees on shared fixtures (§7).

---

## 6. Changes to `morps-scsv`

`object.rs`:
- `Nf` becomes 32 bytes, a digest; the keys record holds `nf_cur`, `nf_next`.
- Ledger references stay `(N, root)` pairs. `H_LEDGER` has no caller.
- Add kinds `SEND`, `DEP`, `XI`, `PREP`, `DEPNF`.
- Add kinds `FIN` and `COIN`. Remove `NULLIFIER`, `EPOCH`, `DEPOSITS`, `RECV`, the
  `nf_dep` tree and the epoch fields.
- Records as in §3.3, sigil as in §3.5, the statement as in §3.7.

`transition.rs`:
- Replace `batch_send` with `send`: 16 coins as one subtree (§4.3).
- `ratchet` and `coin_proof` take `PREP` and share §4.5.
- `exclude` follows §4.2 and §4.4: it moves the anchor, over 32-byte keys,
  and its finalise bit selects the output. The ledger record loses `exclEnd`
  and gains the history.
- `ratchet` appends the finalisation and resets the pending tree (§4.6).
- `genesis` and `deposit_coin` share the account builder.
- `deposit_coin` follows §4.8, and `receive` §4.9.
- `lib.rs`: the index table, seven entries. `LG_T` stays 3.

`gadget.rs`:
- `absent` and `insert` over 32-byte keys in byte-lexicographic order, on one
  gap leaf.
- The publication check of §4.5 as one gadget.
- A constant comparison against `MAX_MONEY`.

`tree.rs`: one counted tree type for the ledger, the pending coins and the
history, and one gap tree
for the window and the received set.

`testing.rs`: the worked history as the shielded_csv wallet runs it:
1. genesis;
2. send;
3. exclude, then exclude with the finalise bit;
4. a coin proof by the payee before the sender ratchets;
5. ratchet;
6. receive;
7. a second finalisation, checking the history's two leaves.

Docs: `shielded-csv.md` §§3–9 and §11 follow §§3–4 here, and
`shielded-csv-implementation.md` §§2, 5 and 10 are updated. `hash-function.md`
§5 reserves `0x15`.

---

## 7. Evidence owed

AGENTS §8 asks that a second implementation be checked against the first.
- **Known answers shared by both repositories:** one payload per kind, its
  digest, and each tree's empty root and `StateRoot::genesis`. These are
  computed once in Python with `hashlib` and pinned in `shielded_csv_core::hash`
  tests and `morps-scsv` tests.
- **Shared fixtures:** a shielded_csv `testing` history serialized as plain
  witnesses (states, coins, tiles, paths), read by a `morps-scsv` test that
  fills each step and checks the rows hold. The tamper harness runs on the
  resulting proofs.
- **Refusal parity:** each named `RelationError` that rests on a constraint
  has a matching refused witness in `morps-scsv`. Policy checks are excluded:
  receipts, attested roots, freshness.
- **Budgets:** per-transition hash, pool and row counts asserted, replacing
  the figures here.
- **Size and prover cost** (AGENTS §8): stored entries, the SC file, and the
  `prover_memory` records, against the built application, replacing the
  modelled figures of §4.10.

---

## 8. Decisions this reverses, and open questions

**Owner decisions this would reverse.** Each needs sign-off.
1. **BatchSend** (2026-11-09: one batch of 64 coins per epoch, immediately
   before Ratchet) → 16 coins a `Send`, any number of them before a
   finalisation (row 11). The epoch tree existed so a coin proof could find
   `ℓ_pub` in the sender's account, and `CoinProof` no longer reads that
   account. The history tree is its successor, and no coin proof reads it.
2. **128-bit nullifiers** (2026-10-25) → 32-byte digests of a verification
   key (row 7).
3. **Coin ID top bit** (2026-11-10) → the spec's `H_SEND`/`H_DEP` (row 13).
4. **`nf_dep` and the deposit tree** (2026-11-10) → the spec's deposit
   account, with a hashed nullifier (row 20). `D_D` goes; the deposit coins
   are a pending tree of depth `D_P`.

**Kept, in a new form.** Exclusion in the account (`Exclude` merged with the
ledger update, 2026-11-09) stays (row 10). Its counter `exclEnd` goes: the
account's anchor moves in its place, which changes what `anchor` means
(§3.3).

**Changes to the spec's text, for sign-off.** §5.4 lists them. Six change
what a proof exposes or binds, or what an account holds:
- the account proof exposes `cm` only (row 19);
- proven objects hold ledger references as pairs (row 8);
- the prepared statement and the publication check name a sigil by
  `(nullifier, cm, anchor)`, not by its signature (§3.5);
- `anchor` changes meaning and `Exclude` changes it (row 10);
- `PrepareSigil` is not a relation: the last `Exclude` outputs its statement
  (§4.4);
- `sentCoins` and `finalisedIndex` become the pending tree and the history,
  whose leaf is `(R, N, ℓ_pub)` (§3.4).

**Open.**
1. **Mint.** The demo issues value with no relation. Under proofs a minted
   balance is unprovable. Options:
   - build deposits before replacing the stubs;
   - add a `Mint` transition to a demo-only key, which is unsound for real
     value;
   - leave minted wallets on the stub until deposits land.
2. **Re-proving an old coin under a later sigil.** shielded_csv allows it,
   with a later time (`claim::coin`). Here a coin proof opens the sigil that
   finalised the coin, which stays on the ledger. A proof under a later sigil
   would be a new transition that opens a history leaf.
3. **Who else can produce exclusion.** Here only the account's owner folds
   tiles. An archive or a shared proof would need a statement of its own and
   the spare eighth slot.
4. **Rewinding after a fork.** The history holds each finalised batch of
   coins and its publication root. It does not hold the received set or the
   balance at that point, so a rewind that restores them needs more than a
   history leaf. No transition reads it, and whether restoring a state whose sigil sits on an abandoned
   fork is safe is a consensus question not addressed here.
5. **More than one asset.** Proposed and not designed: an `asset` field on
   the coin, and a small tree of `(asset, balance)` slots in place of
   `balance`, one slot opened a `Send` or `Receive`. It needs an issuance
   rule, an asset ID that fits the coin statement, and a native-asset check
   at the bridge.

## 9. Not checked

- The 256-bit gap absence is checked at the rows only by `morps-scsv`'s own
  honest and refused witnesses; nothing on the shielded_csv side exists to
  compare it with.
- The moving anchor's soundness is the argument of §4.2, on paper. Two parts
  were not checked further: the two-case argument that no
  `prefix(anchor, ℓ)` is needed, and how shielded_csv's root-authentication
  rule treats the unsigned intermediate roots.
- The reading of §4.1, that a second account reusing `nf_0` under another
  root is a different account and harms nobody else, is not argued.
- The nullifier hash needs second-preimage resistance and not collision
  resistance (two keys with one nullifier are one nullifier to every check).
  This is a paper claim, and it relies on consensus checking `nf = H_nf(vk)`.
- The duplex/`H` overlap of §1.2 was checked numerically on one random
  payload, by a scratch script against the `hash.rs` known answers. The
  claim that no other value is opened under both functions comes from the
  hash-site inventory, not from a proof.
- The layouts of `sparse-merkle-tree` and `merkle-cbt` were not read from
  source. They are deleted, so nothing here depends on them.
- shielded_csv was read at `32c55b9`, and nothing there was built or run.
