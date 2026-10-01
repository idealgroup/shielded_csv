# Account relations

Read for relation or witness changes alongside the corresponding section of the
[protocol specification](spec/glass-coins.md) and [implementation status](status.md).

## Relations (`crates/core/src/relations`)

The spec's relations as executable checkers. Each takes the witnesses a prover
would present — the claimed output state included — and constrains them against
each other, panicking on the first violated constraint. `state_transition` holds
the six account transitions (genesis, initialise, update ledgerState, ratchet,
incoming coin, outgoing coin); `exclusion`, `publication` and `coin` hold the
evidence checks they share.

**The consensus window `B` is a public input to the relations.** `initialise`
and `ratchet` take `window_blocks`, which `check_exclusion` and
`check_publication` check the evidence against: the verifier holds it as the
rule of the ledger the account lives on, the same value the ledger, publisher
and wallet are configured with, and never reads it off a witness. Nothing in
`crates/core/src/relations` consults `parameters::B` directly.

**No relation verifies a validator signature.** This design keeps BIP340 root
authentication outside the hash-only relation checks. Every root checked by a
relation is one the account already commits
to, or a witness pinned by a hash-only proof: `check_publication` verifies the
inclusion proof *under the anchor the claimed state names*; `check_exclusion`
verifies tiles under whatever root the prover ended the range at and chains
that root to the claimed anchor (`ExclusionEvidence`), so the sigil's own
`anchor` field plays no part; and `check_ledger_state_advance` proves the
target root an append-only extension of what the account already held. The vRPC response types carry a `verify_against_root` for this — the
hash-only half of their `verify`. Whether a root was ever signed is the
wallet's question, settled out of circuit. The genesis leaf gives a new wallet
a root from which it can verify extension. Consistency alone does not establish
consensus validity; the [validator trust boundary](status.md) still applies.

Relations thread an `Account { state, proof }` forward — each recursively
verifies the prior `proof` (the stub) and returns its own. The proof's public
inputs are the state's `anchor`, its sent-coins root and its finalised index;
every relation carries all three (`genesis` sets them, `initialise`/`ratchet`
move the anchor and the index, `outgoing_coin` moves the root, the rest pass
them through) and `Account::verify` holds each equal to the state's field,
the stand-in for the in-circuit constraint. Where a relation
needs the anchor's place in history — the start of the next exclusion range —
it takes a proof locating the root (its newest block, opened under it), never
a number.

`AccountState.initialised` records that an account's ID-derived fields —
`identity` and its genesis `pubkey` — have been checked. Only `initialise`
checks them, only a sigil publication sets the flag, and `ratchet` requires it.
The flag rather than the proof marker, because an account can advance its ledger
state or move coins before initialising, and any of those would replace a
`Genesis` marker while leaving those fields unchecked. An account whose fields
do not derive from its ID can therefore still be built and can still receive
coins — it just can never spend them.

`wallet::tests::a_wallet_satisfies_the_whole_relation_chain` drives one real
wallet through all six in order, each relation's output feeding the next, and
ends by asserting the chain's account equals the wallet's own state.

## Proof boundary

`TxProof` and the relation proof markers have stub verification. Hash derivations,
Merkle/MMR openings, scalar checks, and output-state assertions execute; recursive
proof soundness is not implemented. Validator signatures are checked by callers
outside the relations. The [spec's complete-state binding](spec/glass-coins.md)
is a stronger requirement than the three exposed fields in the current stub.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.
