# Account relations

Read for relation or witness changes alongside the corresponding section of the
[protocol specification](spec.md) and [implementation status](status.md).

## Relations (`crates/core/src/relations`)

The spec's relations as executable checkers. Each takes the witnesses a prover
would present — the claimed output state included — and constrains them against
each other, returning the first violated constraint as a `RelationError`
(`StaleExclusion` when the sigil landed more than `B` blocks after the last
block its exclusion range covered, which fresher evidence can fix; `Violated`
naming any other), so a
wallet can run them on its own transitions. `state_transition` holds
the five account transitions (genesis, update ledgerState, ratchet, incoming
coin, outgoing coin); `exclusion`, `publication` and `coin` hold the
evidence checks they share.

Publication-gap arithmetic uses checked subtraction throughout: an exclusion
endpoint at `u64::MAX` is rejected rather than panicking or wrapping in release.
The full ratchet already derives that endpoint from an authenticated, bounded
history ordinal; the arithmetic check also protects standalone helper callers.

**The consensus window `B` is a public input to the relations.** `ratchet`
takes `uniqueness_window`, which `check_exclusion` and
`check_publication` check the evidence against: the verifier holds it as the
rule of the ledger the account lives on, the same value the ledger, publisher
and wallet are configured with, and never reads it off a witness. Nothing in
`crates/core/src/relations` consults `parameters::UNIQUENESS_WINDOW` directly.

**No relation verifies a validator signature.** This design keeps BIP340 root
authentication outside the hash-only relation checks. Every root checked by a
relation is one the account already commits
to, or a witness pinned by a hash-only proof: `check_publication` verifies the
inclusion proof *under the anchor the claimed state names*; `check_exclusion`
verifies tiles under whatever root the prover ended the range at and chains
that root to the claimed anchor (`ExclusionEvidence`), so the sigil's own
`anchor` field plays no part; and `check_ledger_state_advance` proves the
target root an append-only extension of what the account already held. The vRPC response types carry a `verify_against_root` for this; their
`verify` is the same check under the root the response names, and neither
involves a signature. Whether a root was ever signed is the wallet's
question, settled out of circuit with the validator (`crates/core/src/validator.rs`). The genesis leaf gives a new wallet
a root from which it can verify extension. Consistency alone does not establish
consensus validity; the [validator trust boundary](status.md) still applies.

Relations thread an `Account { state, proof }` forward — each recursively
verifies the prior `proof` (the stub) and returns its own. The proof's public
inputs are the state's `anchor`, its sent-coins root and its finalised index;
every relation carries all three (`genesis` sets them, `ratchet` moves the
anchor and the index, `outgoing_coin` moves the root, the rest pass
them through) and `Account::verify` holds each equal to the state's field,
the stand-in for the in-circuit constraint. Where a relation
needs the anchor's place in history — the start of the next exclusion range —
it takes a proof locating the root (its newest block, opened under it), never
a number.

`genesis` checks an account's identity against its anchor and genesis
`pubkey` (with the salt as witness), and `check_advance` carries `identity`
forward unchanged, so every later state is bound by that one check. An
account's first publication is an ordinary `ratchet`.

The wallet runs these checkers on its own transitions (`Wallet::advance` in
`crates/wallet/src/wallet.rs`) and persists the `Account.proof` each returns;
`wallet::tests::a_wallet_satisfies_the_whole_relation_chain` also drives one
real wallet through all five in order, each relation's output feeding the
next, and ends by asserting the chain's account equals the wallet's own state.

## Proof boundary

`TxProof` and the relation proof markers have stub verification. Hash derivations,
Merkle/MMR openings, and output-state assertions execute; recursive
proof soundness is not implemented. Validator signatures are checked by callers
outside the relations. The [spec's complete-state binding](spec.md)
is a stronger requirement than the three exposed fields in the current stub.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.
