# Wallet state and payment lifecycle

Read for account keys, signing retries, recovery, or wallet service changes.
See [payment objects](protocol.md) for coin commitments.

## Client root-update

A client authenticates roots with its pinned validator. To adopt a newer root it
advances its **ledger state** with an MMR consistency proof that the old root is
a prefix of the new one. Its **account anchor** stays at the last finalisation
(or the ID's creation root before initialisation). Each flow fetches its evidence:
`finalise` needs a lifetime exclusion range; `ratchet` needs the pending sigil's
publication; `receive` needs the sender's coin proof and a history connection to
the receiver's ledger state. Services supply proofs within vRPC retention, with
archive fallback beyond it. See `crates/wallet/src/wallet.rs` and
`crates/wallet/src/service.rs` (`advance_anchor`, `fetch_consistency`, `Wallet::try_advance_anchor`).

## Account ID, addresses, and keys

Everything account-side hangs off the spec's **ID** — `(randomSeed,
ledgerState)` — fixed once at `Wallet::generate` and never moved. The following
preimages derive from it, domain-separated by a leading tag byte and all
**protocol format** (`crates/core/src/resource/id.rs`, documented side by side there):

| quantity | preimage | role |
|---|---|---|
| identity | `H(0x01 ‖ seed ‖ accumulator)` | what addresses commit to |
| genesis key | `H(0x02 ‖ seed ‖ accumulator)` | nullifies the first transition |
| address blind | `H(0x03 ‖ seed ‖ i_le)` | per-index, so blinds are re-derivable |
| address | `H(0x04 ‖ identity ‖ blind_i)` | a diversified address |
| key-schedule master | `H(0x06 ‖ seed ‖ accumulator)` | BIP32 master of the keys after genesis |
| sigil message | `H(0x07 ‖ cm(σ) ‖ anchor)` | what a sigil's signature is over |

(`0x05` tags the re-hash step of the digest→scalar mapping.) Ephemeral keys
after genesis are the BIP32 children at `index + 1` of that master
(`IDSeed::ephemeral_privkey`), so the whole key schedule — and with it both
keys a state carries — reconstructs from `(seed, accumulator, index)`, and one
seed bound at two accumulators has two disjoint schedules rather than one
shared past the genesis key. The tags matter: identity, genesis key and
key-schedule master all hash the *same two inputs*, and nothing else keeps
them apart.

**Only the genesis transition commits a signing nonce**; every later state has
`nullifier_nonce = None`. The spec's
*Initialise* relation constrains the ID-derived scalar `x` and then
`k + e·x = s (mod r)`, using the BIP340 challenge that consensus checked over
the nonce point, public key, and commitment-and-anchor signing message.
The account's genesis key arrives as a *scalar* and the
thing published on-chain is a *point*, and that equation is how the two are
tied together without elliptic-curve arithmetic in the circuit. It binds only
because `k` was committed before `e` could be known — with `k` free the prover
would set `k = s − e·x` and the relation would hold for any key. *Ratchet*
deliberately has **no** such check: from the first transition on, keys move
forward as points (`σ_{i+1}.pubkey = Σ_i.nullifier`), anchored at that one
scalar-to-point link, and the signature itself is verified publicly by
consensus (`Ledger` ingest) rather than in-circuit. So `Wallet::finalise` uses the
committed nonce at index 0 and BIP340's own message-derived nonce afterwards,
where it cannot repeat across two different states. No later state carries a
nonce at all: a committed value nothing ever matches would only mislead the
circuit that eventually reads it.

**The genesis nonce is drawn once, at `Wallet::generate`**, and the genesis
state commits to it from birth. It has to: an account can receive coins before
it ever spends, so `genesis` requires the nonce present the moment the state
exists rather than materialising at signing time. It is kept as
`Wallet::genesis_nonce` — the one piece of key material the seed cannot
reproduce, and the witness the Initialise proof opens — and `rotate_keys` puts
it back into the state at index 0, so a keyfile reload rebuilds the same
commitment.

Because that `k` is then fixed for the life of the genesis state, two
*different* first payments signed under it would share one nonce across two
messages and expose the key. The wallet therefore never signs a second
message under it: `Wallet::finalise` stores the sigil it signed, every
transition is refused until that sigil is ratcheted on, and a retry resends
the stored sigil (`Wallet::pending_transaction`) rather than signing again.
The one way out is proving the pending sigil **dead**: a lifetime range for
its nullifier from the sigil's own anchor to the validator's signed root
shows it unpublished since, and the range's two ends show the anchor at
least `A` blocks behind the tip, which every block from then on rejects.
`Wallet::abandon_dead_finalisation` checks both, drops the sigil, and at
genesis draws a fresh `k`. A real recursive prover would also have to rebuild
the genesis proof and its descendants; see [status](status.md). At most one sigil
under a key is ever alive, so two publications of one key — which consensus
could not stop if they arrived more than `B` blocks apart, and which would
leave the account unable to prove exclusion at its next spend — cannot arise
from the wallet's own retries.

The nonce pairs with the state's **`pubkey`** — the key its own spend exposes —
rather than with the upcoming key in `nullifier`. That is what makes Initialise
satisfiable at all: the relation checks `k` against `x = H(id)`, which is the
genesis state's pubkey, so a nonce riding with the upcoming key would have
nothing to check against. The local spec's Account and `checkGenesisKey`
sections explicitly assign this nonce to the genesis signature.

`WalletService::finalise` persists the signed sigil *before* submitting it
(`crates/wallet/src/service.rs`). A failed submit leaves the account pending on that
sigil, and the next `finalise` resends it unchanged. The service treats an
already-submitted response as a completed submission; the subsequent `ratchet`
must still match the accepted publication to the exact pending sigil.
The publisher refuses a stale-anchored sigil at `submit`
(`SubmitError::StaleAnchor`, the same rule ingest applies, via
`Ledger::anchor_is_fresh`), and on that answer `finalise` proves the sigil
dead, drops it, and signs afresh in the same command. A root the publisher's
ledger has never had is a different answer (`SubmitError::UnknownAnchor`,
HTTP 503): the publisher is most likely behind the vRPC that signed it, so the
sigil stays pending and `finalise` says to resend later. No other path
re-signs a state, at any rotation index.

The keyfile (format-versioned; `Wallet::from_keyfile` refuses another
version) stores the committed `AccountState` whole, plus the wallet-only
material around it (seed, the BIP39 entropy it derives from, rotation index,
state blind, ID accumulator, issued-address counter, the pending sigil, the
transfer history, genesis nonce, and the plaintext received and sent coins
behind the state's accumulator roots). Keys and address blinds re-derive from
the seed, bound accumulator, and counters. **The random genesis nonce does not**;
it must be preserved, together with pending state and coin witnesses. A mnemonic
alone is not full wallet recovery. `Wallet::build` reconstructs identity and
keys, checks coin roots and the finalised watermark, and refuses a pending sigil
whose pubkey, commitment, or anchor differs from the stored state. This field
check does not itself verify the pending signature. `ratchet` later matches the
accepted publication against the pending sigil. Storing the
struct rather than the handful of
non-derivable fields keeps one field list instead of two as the state grows its
finalisation half.

**The `accumulator` in those preimages is `StateRoot::digest()`** — the history
MMR root itself (the genesis root when no later root is supplied). The bound
value has to keep its meaning forever, and that root can: it is append-only, so
"the bound root is an ancestor of the current one" stays provable by an MMR
consistency proof against any later signed root (the spec's *Update Global
Accumulator* check), it is the ledger's own content commitment rather than a
derived index, and **every node shape signs it** — `Pruned` and `Archival`
maintain the same history MMR and produce identical `StateRoot`s over the same
history. The bound root is also the account's anchor until its first ratchet:
`genesis` sets the two equal, `initialise` holds the ID it derives the
identity and genesis key from to that anchor, and `Wallet::build` refuses a
keyfile where an unratcheted account's anchor and ID accumulator disagree —
so one ID cannot stand up two accounts anchored at different roots, each
proving exclusion only from its own.

Binding the accumulator is also what makes an identity **unique per point in the
chain** — the spec's requirement that an identity be unique with regard to a
block height/hash. The accumulator sits inside the identity preimage, so one
seed at a different accumulator is a *different* identity, with a different
genesis key and first nullifier, rather than a second instantiation of one.
Reusing the same pair reproduces the same genesis nullifier, so duplicates
collapse at finalization and only one can ever spend.

**Addresses commit to the ID, not to a key** — the spec's "commitment to an
account ID, blinded for recipient privacy". Varying `i` gives **diversified
addresses**: many valid at once, mutually unlinkable, so a payer holding one cannot
link it to payments made to another. Blinds derive from the seed, so the keyfile
persists only an issued counter (`addresses_issued`) and a seed-plus-counter
recovery with the same ID accumulator restores every address.
`AccountState.identity` pins the one identity;
`Wallet::new_address` issues; `wallet address --new` on the CLI.

**The accumulator is a creation lower bound, not a freshness requirement**, so
`generate` never needs connectivity. `Wallet::generate_at` binds the best root the
device knows; `Wallet::generate` falls back to the genesis root
(`StateRoot::genesis()`), a protocol constant. Either way the account's
`ledger_state` starts at the bound root — the spec's Genesis constraint (set
`ledgerState` to the bound accumulator) — and every later root must prove
itself an append-only successor by consistency proof; no wallet ever takes a
first root on trust. A stale root is sound — it only lengthens the genesis
lifetime-uniqueness range, and the genesis root gives the full-history range.
Consequently `next_nullifier()` is **stable from birth**: later anchoring
never moves it, so an address handed out at creation stays valid.

Keys after genesis keep the demo's BIP32 rotation (child `index + 1`) — the spec's
freshly-random per-finalisation key is a separate, unaddressed divergence. As with
everything PCD-shaped here, nothing *enforces* these derivations (`Sigil::verify`
only checks a signature by whatever key signed); this makes the data flow carry the
right witnesses for a real circuit.
