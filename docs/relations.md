# Account relations

Read for relation or witness changes alongside the corresponding section of the
[protocol specification](spec.md) and [implementation status](status.md).

## Relations (`crates/core/src/relations`)

The spec's relations as executable checkers. Each takes the witnesses a prover
would present — the claimed output state included — and constrains them against
each other, returning the first violated constraint as a `RelationError`
naming it, so a wallet can run them on its own transitions. They are the two
proofs of the spec ([relations](spec.md#relations)): the account proof, which
every account transition makes, and the prepare proof, the one proof a sender
hands over.

- `state_transition` holds the five account transitions, one module each:
  `genesis`, `exclude` (with its witness `Exclusion { to, chain, tiles }`, three
  tiles a step, `Exclusion::padded` repeating the first tile for a shorter
  step), `outgoing_coin` (Send, sixteen slots), `ratchet` and `incoming_coin`
  (Receive), plus `check_mint`, the demo's unbacked issuance, which only `Mock`
  proves.
- `prepare` holds the prepare proof: `PrepareWitness::{Sigil, Finalised}` is
  its bit `f`, `PrepareStatement::{Sigil, Finalised}` the preimage of the one
  digest it states (`PrepareStatement::digest`: `H_PREP(ξd ‖ R ‖ N)` or the
  finalisation's leaf `H_FIN`), and `Prepared { statement, uniqueness_window,
  proof }` the proof a sender hands over.
- `publication` holds `check_publication`, the spec's `verifySigil`, over a
  `Publication { inclusion, published_at, prefix }`.
- `coin` holds `SentCoin { prepared, coin, opening, publication }`, a coin: a
  prepare proof with the coin's leaf, its path in the pending tree the proof
  states and, for a prepared sigil, its publication. `SentCoin::check` is the
  one check of a coin and returns its time; the wallet runs it before proving
  Receive, Receive runs it, and the bridge runs it in place of proving anything.

`Chain::{Extends, Within}` is the witness bit of the spec's `newer`: the order
of two ledgers on one chain, with the one prefix proof from the older to the
newer. Exclude and Receive take one.

The relations hold only the checks a proof system will arithmetize. The claimed
record they check is built by an `AccountRecord` method (`send`, `receive`,
`exclude`, `ratchet`, `mint`), which the relations also build their expected
record with; the wallet reaches each through the `AccountState` method of the
same name, which moves the state to that record in place, updating the coins,
finalisations and trees the state keeps, and returns the witness the relation
takes (the sixteen coins a Send appends, or the insertion proof a Receive was
inserted under); `AccountState::undo` returns it to the record before. The
state also supplies the other witnesses (`received_absence`, `sent_opening`,
`finalisation_opening`). A step past a tree's capacity is refused with a typed
`BalanceError` (`PendingFull`, `FinalisationsFull`, `ReceivedFull`). Everything
else belongs to the wallet and its services: the handoffs and the pending coin a
payee completes (`claim::coin`), signatures, receipts, validator attestations,
vRPC responses and the mailbox key.

The relations are the proof system's seam, the trait `AccountProver`: one prove
method per transition (`genesis`, `mint`, `send`, `exclude`, `ratchet`,
`receive`) and one for the prepare proof (`prepare`), and one decide method per
proof kind (`verify_account`, `verify_prepared`). Every prove method takes a
caller-supplied 256-bit `seed`, the one seed the prover's randomness is
expanded from; `Mock` ignores it, tests pin it, and the wallet draws it from the
OS. Its associated types are the proofs `AccountValidityProof` and `Prepared`
carry, and those statements, with `Account`, `SentCoin`, `PendingCoin`,
`CoinHandoff`, `WithdrawalClaim` and the wallet, are generic over the prover
with `Mock` as the default. `Mock` checks each relation in the clear and returns
stub proofs: its account proof names the transition that made it, and its
prepare proof holds the digest it states. A real prover implements the trait
instead, and refuses `mint`. A relation that consumes a predecessor statement
decides it with the same prover.

A prover in another crate implements the trait with public API alone
(`crates/core/tests/external_prover.rs` wraps `Mock` in a newtype this way).
`Account::from_transition` builds a transition's result from the claimed state,
its opening and the prover's proof; `Account::blind` is the predecessor
commitment's opening, a private witness; on `AccountValidityProof`,
`relation()` is the prover's proof and `with_relation` carries a statement over
to another prover's proof type. `Prepared` and `SentCoin` have public fields,
and `SentCoin::opens` is the hash-only opening check a payee makes on delivery.

Publication-gap arithmetic uses checked subtraction throughout: an anchor or a
block ordinal at the edge of `u64` is rejected rather than panicking or
wrapping in release.

**The consensus window `B` is a public input to the relations.**
The prover holds it (`Mock { uniqueness_window }`), so no relation takes it as
an argument. Account and prepare proof decisions check the statement's
`uniqueness_window` against the prover's. Each transition decides its
predecessors with that same prover. Exclude uses it to check the spacing of its
tiles. The publication check uses it to check the distance from the sigil's
anchor to publication. The wallet and `WalletService` decide with the wallet's
prover, which the `Mock` constructors build from the network's or keyfile's
window and `Network::check` matches to the network's. The node's bridge
(`Bridge<S, P = Mock>`) holds one prover, built once when it opens (`Mock` from
the node's consensus window, or any prover through `Bridge::open_with_prover`,
which awaits the ledger's lock to read the window from the ledger it is given,
so the two cannot disagree), and checks claims on submission
(`WithdrawalClaim::verify`) and completes and checks pending coins on settlement
with it. Independently of that prover, the bridge requires every handoff's
`uniqueness_window` to be its ledger's consensus window, at admission and at
settlement. It keeps the coin it completed for a settled pending coin, and
refuses to open a claim log holding a claim, or such a completed coin, its
prover cannot decode or does not decide under that window (the node exits 78,
and its systemd units do not restart it); it decides both again before any
payout. The statement equality is executable in Rust. The proof markers are
stubs, so cryptographically enforcing the window inside a recursive proof still
requires the proof backend.

Prepare with `f = false` requires the account caught up, `anchor =
ledger_state`, and names the sigil by `ξd = H_XI(nf_cur ‖ cm ‖ anchor)`, so the
sigil's signed anchor is the account's anchor. Thus `A ≤ B` guarantees that an
admitted publication can use the original preparation, and receiver expiry uses
the same anchor as sender recovery. `PendingCoin::verify` checks that the
prepare proof names the handed-over sigil: its nullifier's digest, its
commitment and the signed root of its anchor.

The publication check opens the sigil's leaf at its digest `ξd`, with the
public nonce and publisher as free witness. It reads no signature. Every caller
that matches a publication to a signed sigil first matches the signed sigil to
it, BIP340 signature included (`InclusionResponse::matches_sigil`), so a
different response scalar cannot open the same leaf: `Wallet::ratchet`,
`PendingCoin::complete` (so every pending-coin completion, the wallet
service's and the bridge's included) and the bridge's settlement.

**No relation verifies a validator signature.** This design keeps BIP340 root
authentication outside the hash-only relation checks. Every ledger checked by a
relation is one the account already commits to, or a witness pinned by a
hash-only proof: Exclude opens its tiles under the ledger `ℓ` it moves the
anchor to and orders `ℓ` against the account's ledger state by one prefix proof
(`Chain::newer`); the publication check opens the sigil's block as the newest of
the publication ledger the coin names and chains the sigil's anchor to it by a
prefix proof; and Receive orders the coin's time against the account's ledger
state the same way. The relations take the protocol objects, not the vRPC
responses that carry them: Exclude takes `HistoricalNonInclusion` tiles, and
the publication check takes the `SigilInclusion` (record, block-tree path and
block), whose `opens` checks it under a root its caller names. A response's own
`verify` is the same check under the root the response names, and neither
involves a signature. Whether a root was ever signed is the wallet's question,
settled out of circuit with the validator (`crates/core/src/validator.rs`). The
genesis leaf gives a new wallet a root from which it can verify extension.
Consistency alone does not establish consensus validity; the [validator trust
boundary](status.md) still applies. The intermediate ledgers a dormant
account's Exclude steps pass through are signed by nobody; the last is the
anchor of a sigil, which consensus checks against its own history.

Each proof's statement is one digest. An account transition produces an
`AccountValidityProof { commitment, uniqueness_window }` whose digest is the
commitment to the complete output state, made with the transition's private
blind; a prepare proof's is its statement's digest. The backend proof
representation is internal. The recursive verifier is currently a stub. The Rust
`Account::verify` check decides the proof with the prover (`verify_account`,
which compares the statement's `uniqueness_window` with the prover's window)
and opens its commitment with the state and blind, which is what every
transition consuming an account checks of it; a minted state therefore carries
a proof of its own (`AccountProver::mint`).

Ratchet consumes the account's own prepare proof, not its account proof: it
decides the prepare proof, requires a prepared sigil (`f = false`), runs the
publication check, opens the sigil's commitment and nullifier to the finalised
state, and constrains the output state. Prepare with `f = true` opens one of
the account's finalisations, any past one, in its finalisations tree and states
its leaf; a coin of that finalisation then needs no publication, which the
Ratchet already checked. The wallet keeps no proof of an earlier state:
`Wallet::coin_proof` proves such a prepare proof from the current account on
demand.

Exclude rests on an invariant of every valid account state: `nf_cur` is absent
from every block after the account's last finalisation through the anchor's
newest block, and `anchor` is a prefix of `ledger_state`. Genesis sets the two
ledgers equal, Ratchet sets both to the publication ledger, Exclude moves the
anchor over tiles that show the key absent and the ledger state to the newer of
the two, and Send and Receive leave `anchor` alone and only extend
`ledger_state`. So Exclude needs no prefix proof from the anchor to `ℓ`, and
its first tile may sit up to `B` after the anchor ([Exclude](spec.md#2-exclude)).

`genesis` checks an account's identity against its anchor and genesis
nullifier digest (with the salt as witness), and every later transition carries
`identity` forward unchanged, so every later state is bound by that one check.
An account's first publication is an ordinary `ratchet`.

The wallet runs these checkers on its own transitions (`Wallet::advance` in
`crates/wallet/src/wallet.rs`) and persists the account proof each returns.

## Proof boundary

`TxProof`, `Mock`'s `RelationProof` and its `PrepareProof` have stub
verification. Hash derivations, sigil commitment openings, Merkle openings,
prefix proofs and transition constraints execute in Rust. The recursive verifier
must authenticate the proof statements, and its circuits must enforce the
complete predecessor-state openings in the
[spec](spec.md#account-proof-binding). Callers verify validator signatures
outside the relations.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.

## What the MORPS prover owes

The relations above are what a MORPS prover must prove, at the layouts of the
[spec](spec.md#hashes). MORPS's design was written against an older
shielded_csv; these are the changes and confirmations it owes to match this
one. Paths are in the MORPS repository: `docs/shielded-csv.md`,
`docs/shielded-csv-compatibility.md` (the compat doc),
`docs/multi-proof-architecture.md` (the multi-proof doc), `docs/hash-function.md`
and the `morps-scsv` crate.

**Hash**

- Register side-channel byte `0x15` as the never-proven application family in
  `docs/hash-function.md` §5 and in `morps_hash::domain`. shielded_csv hashes
  every unproven string with it, payload `len_le64 ‖ data`.
- Rewrite the withdrawal commitment in the compat doc §3.9 to that format:
  shielded_csv computes `H(0x0e ‖ len(script)_le16 ‖ script ‖ salt)` as an
  unproven hash, its payload prefixed by `len_le64` like every unproven
  string, where §3.9 writes the preimage with no length prefix, followed by
  `0x15`.
- Confirm the proven record format in `docs/hash-function.md` §5 (`0x14`): the
  bare 128-byte payload, the kind word `"SCSV" ‖ 0^3 ‖ kind` at bytes
  120–127, a tree node as four children with no kind word. shielded_csv's
  known answers equal `morps-scsv`'s.
- The nullifier digest is `nf = H(0x29 ‖ key)` in the unproven family
  (shielded_csv's gap-tree `key_of`), as compat doc row 7 says; MORPS never
  sees a key or a signature.

**Trees and ledger**

- Build the window at depth `D_W = 15`, not 10: `docs/shielded-csv.md` §1.3
  depth table and §4.3, and the `morps-scsv` fixtures.
- Build the window in arrival order, by inserts into an empty gap tree (the
  retained blocks oldest first, each block's nullifiers in accepted order), not
  sorted: `morps-scsv/src/tree.rs` `GapTree::sorted`, the fixtures in
  `morps-scsv/src/testing.rs`, `docs/shielded-csv.md` §4.3 and the compat doc
  §3.6, whose table says consensus rebuilds it in sorted order. The absence
  check takes the gap leaf's position as witness, so the circuit is unchanged.
- Use the network's identity in the genesis block leaf's sigil-root slot,
  `H_BLOCK(W_∅ ‖ net ‖ 0)`, where the compat doc §3.1 and `docs/shielded-csv.md`
  §3.1 have `S_∅`. Every network's genesis `StateRoot` differs; fixtures that
  build `StateRoot::genesis()` (`morps-scsv/src/testing.rs`) must use it.
- The block leaf's height field is the block's ordinal under validator
  sequencing and the DA height under L1 sequencing. MORPS calls it `daHeight`
  (`docs/shielded-csv.md` §3.1, `object::block::DA_HEIGHT`); only the name
  differs, and no constraint reads it.
- Check the circuit's capacity bounds against shielded_csv's: an append tree
  (ledger, pending, finalisations) holds at most `4^D − 1` leaves; an indexed
  tree (window, received) at most `4^D − 2` keys, the sentinel and one free
  position excluded (`docs/shielded-csv.md` §3.2, `N < 4^{D_L}`, and §7.1,
  `n′ < 4^{D_R}`); the sigil tree may fill all `4^8` positions.
- Confirm the prefix proof algorithm against `docs/shielded-csv.md` §3.4:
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
  pending tree holds at most 4,080 coins (255 Sends; owner decision,
  2026-11-27), where `morps-scsv` `send` checks `N′ ≤ 4^{D_P}`
  (`morps-scsv/src/transition.rs`, compat doc §3.4 and §4.3). Harmless, since
  the native check is stricter; MORPS may keep it or tighten it to
  `N′ < 4^{D_P}`.
- Receive's insert must append at the index `n` the coins record holds (compat
  doc §3.6), read from the record, not from the witness path. The received set
  is keyed by the coin ID `H_SEND(tag)` itself.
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
