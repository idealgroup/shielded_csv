# Account relations

Read for relation or witness changes alongside the corresponding section of the
[protocol specification](spec.md) and [implementation status](status.md).

## Relations (`crates/core/src/relations`)

The spec's relations as executable checkers. Each takes the witnesses a prover
would present — the claimed output state included — and constrains them against
each other, returning the first violated constraint as a `RelationError`
naming it, so a wallet can run them on its own transitions. `state_transition` holds
genesis, ledger state update, ratchet, incoming and outgoing coin transitions,
and the demo mint transition. `prepare_sigil` holds the spec's PrepareSigil and
`verifySigil`, `coin` the coin proof and the pending coin a payee completes
it from, and `exclusion` and `publication` the evidence checks they share.

Publication-gap arithmetic uses checked subtraction throughout: an exclusion
endpoint at `u64::MAX` is rejected rather than panicking or wrapping in release.
`prepare_sigil` derives that endpoint from an authenticated, bounded history
ordinal and carries it in its statement; the arithmetic check also protects
standalone helper callers.

**The consensus window `B` is a public input to the relations.**
`prepare_sigil`, `ratchet` and `CoinProof::prove` take `uniqueness_window`,
which `check_exclusion` and `check_publication` check the evidence against:
the verifier holds it as the rule of the ledger the account lives on, the same
value the ledger, publisher and wallet are configured with, and never reads it
off a witness. Nothing in `crates/core/src/relations` consults
`parameters::UNIQUENESS_WINDOW` directly.

`prepare_sigil` also requires the sigil's signed anchor to equal `ℓ_t`,
the exclusion endpoint. The prepared statement's public verification repeats
this equality even while recursive verification is stubbed. Thus `A ≤ B`
guarantees that an admitted publication can use the original preparation,
and receiver expiry uses the same anchor as sender recovery. Older or newer
sigil anchors are rejected; the account anchor remains private.

The publication check matches the full wallet sigil to the compact inclusion
leaf by key, commitment, anchor and public nonce. It verifies the supplied
BIP340 signature so a different response scalar cannot open the same leaf.

**No relation verifies a validator signature.** This design keeps BIP340 root
authentication outside the hash-only relation checks. Every root checked by a
relation is one the account already commits
to, or a witness pinned by a hash-only proof: `check_exclusion` verifies
tiles under whatever root the prover ended the range at, `ℓ_t`, which the
prepared sigil's statement carries; `verify_sigil` verifies the inclusion
proof *under the publication root the claim names* and chains `ℓ_t` to it by
a consistency proof, and preparation binds the sigil's own `anchor` to `ℓ_t`;
`prepare_sigil` checks a private `ledger_consistency` proof that the committed
state's `ledger_state` is a prefix of `ℓ_t`; and
`check_ledger_state_advance` proves the target root an append-only extension
of what the account already held. The vRPC response types carry a `verify_against_root` for this; their
`verify` is the same check under the root the response names, and neither
involves a signature. Whether a root was ever signed is the wallet's
question, settled out of circuit with the validator (`crates/core/src/validator.rs`). The genesis leaf gives a new wallet
a root from which it can verify extension. Consistency alone does not establish
consensus validity; the [validator trust boundary](status.md) still applies.

An `AccountValidityProof` carries a commitment to the complete output state
and that state's latest `ledger_state`. The state and its opening are private
witnesses. Each relation consuming an account proof calls `Account::verify`,
which invokes the predecessor verifier and checks that the supplied state
opens its commitment and has its stated ledger root. These statement fields
and opening checks define the contract the recursive proof backend enforces.
The backend proof representation is internal to the proof type.

`prepare_sigil` checks that the same state also opens the sigil's commitment.
It checks the key and exclusion range and exposes a `PreparedSigil` containing
the exact sigil, the exclusion root `ℓ_t` and its ordinal, and the sent root and
count. `ratchet` takes the prepared proof as its predecessor, opens that exact
sigil's commitment to its input state, checks publication and constrains the
transition before returning the new state's proof. A payee uses the prepared
proof, publication, and a sent-coin opening to complete the coin proof when
the sigil lands. The account proof remains with the sender.

The private history proof in `prepare_sigil` ties the committed state's
`ledger_state` to `ℓ_t`, and the later publication check ties `ℓ_t` to `ℓ_pub`.
The wallet locates the account anchor at the start of its next exclusion range
by opening the anchor root's newest block. The account proof and commitment
openings remain private witnesses of preparation.

`genesis` checks an account's identity against its anchor and genesis
`pubkey` (with the salt as witness), and `check_advance` carries `identity`
forward unchanged, so every later state is bound by that one check. An
account's first publication is an ordinary `ratchet`.

The wallet runs these checkers on its own transitions and persists the
`Account.proof` each returns. See `Wallet::advance` and `Wallet::ratchet` in
`crates/wallet/src/wallet.rs`.
The demo mint transition checks the predecessor opening, credits the balance
with checked arithmetic and returns a demo proof marker bound to the updated
state. This is unbacked issuance for the demo. Accepting demo mint in a real
proof system would require an explicit issuance policy.

## Proof boundary

`TxProof`, the relation proof markers, `PrepareSigilProof` and
`CoinRelationProof` have stub verification. The commitment openings,
Merkle/MMR checks and transition constraints execute in Rust. A recursive
prover and verifier still need to enforce those constraints against the
[spec's proof statements](spec.md#account-proof-binding). Callers verify
validator signatures outside the relations.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.
