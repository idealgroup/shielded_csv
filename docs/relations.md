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

- `state_transition` holds the six account transitions, one module each:
  `genesis`, `exclude` (with its witness `Exclusion { to, chain, tiles }`, three
  tiles a step, `Exclusion::padded` repeating the first tile for a shorter
  step), `outgoing_coin` (Send, sixteen slots), `ratchet`, `incoming_coin`
  (Receive) and `deposit` (ReceiveDeposit, with its witness `DepositCoin {
  ledger, deposits, coin, opening, inclusion }`: the ledger `ℓ` and deposit tree
  `(R, N)` the deposit sigil is recomputed from (`claim::deposit`), the coin and
  its path, and the sigil's inclusion in its block, the newest of the coin's
  time; `DepositCoin::check` checks it from public data), plus `check_mint`,
  the demo's unbacked issuance, which only `Mock` proves. ReceiveDeposit then
  runs Receive's one credit (`incoming_coin::credit`) with the coin's ID
  `H_DEP(seed)`.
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
`receive_deposit`, `exclude`, `ratchet`, `mint`), which the relations also build their expected
record with; the wallet reaches each through the `AccountState` method of the
same name, which moves the state to that record in place, updating the coins,
finalisations and trees the state keeps, and returns the witness the relation
takes (the sixteen coins a Send appends, or the insertion proof a Receive was
inserted under), and keeps each received coin with its kind
(`claim::coin::Received::{Sent, Deposit}`), which fixes the ID its received
set holds; `AccountState::undo` returns it to the record before. The
state also supplies the other witnesses (`received_absence`, `sent_opening`,
`finalisation_opening`). A step past a tree's capacity is refused with a typed
`BalanceError` (`PendingFull`, `FinalisationsFull`, `ReceivedFull`). Everything
else belongs to the wallet and its services: the handoffs and the pending coin a
payee completes (`claim::coin`), signatures, receipts, validator attestations,
vRPC responses and the mailbox key.

The relations are the proof system's seam, the trait `AccountProver`: one prove
method per transition (`genesis`, `mint`, `send`, `exclude`, `ratchet`,
`receive`, `receive_deposit`) and one for the prepare proof (`prepare`), and one decide method per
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

The publication check (`relations::landing::next`, the landing a
`Landing` carries) opens a published sigil's leaf
`H_PUBL(H_AUTH(d ‖ t) ‖ publisher ‖ head)` in its block's sigil tree and
reads only its head: the leaf's pair and publisher are free witness, and the
sigil's own entry enters through the head, which must link the sigil's
segment over the excluded point's head at the block's ordinal
(`docs/shielded-csv-sigil-mac.md` §5). It reads no signature, and the leaf
binds none, so two valid signatures over one sigil give one leaf.
`PendingCoin::complete` (so every pending-coin completion, the wallet
service's and the bridge's included) runs it after checking that the prepare
statement names the signed sigil, and `next` checks that the block is the
newest of the landing's ledger `published_at`.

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

`genesis` checks `identity = H_ID(anchor.root ‖ nf_cur ‖ salt ‖ anchor.n)`
and commits to the output state, including `nf_cur` and `nf_next`. The wallet
fills them via `AccountRecord::genesis` and `ID::nullifier_digest` at indices
0 and 1. Every later transition preserves `identity`. `Prepare` puts `nf_cur`
in `ξd = H_XI(nf_cur ‖ cm ‖ anchor)`. `Ratchet` checks the state opening and
the inclusion of that `ξd` in the ledger. For a signed sigil,
`Publisher::submit` checks the signature and derives the nullifier from the
public key. Ledger ingest authenticates the bundle or sequenced block and
its account signatures, then uses the derived digest for the window and the
sigil record.

The wallet runs these checkers on its own transitions (`Wallet::advance` in
`crates/wallet/src/wallet.rs`) and persists the account proof each returns.

## Proof boundary

`TxProof`, `Mock`'s `RelationProof` and its `PrepareProof` have stub
verification. Hash derivations, sigil commitment openings, Merkle openings,
prefix proofs and transition constraints execute in Rust. `Account::verify`
checks the state commitment opening and calls the prover. The mock account
decider checks the declared window, so it cannot certify that Genesis or
another transition produced the statement. The recursive verifier must
authenticate the proof statements. Its circuits must enforce the transition
constraints and complete predecessor-state openings in the
[spec](spec.md#account-proof-binding). Callers verify validator signatures
outside the relations.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/shielded-csv-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.

## What the MORPS prover owes

The relations above are what a MORPS prover must prove. Where each layout and
relation comes from, and the changes the MORPS side owes to match this code,
are in [the MORPS document](morps.md#7-what-the-morps-prover-owes).
