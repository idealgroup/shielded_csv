# Account relations

Read for relation or witness changes alongside the corresponding section of the
[protocol specification](spec.md) and [implementation status](status.md).

## Relations (`crates/core/src/relations`)

The spec's relations as executable checkers. Each takes the witnesses a prover
would present — the claimed output state included — and constrains them against
each other, returning the first violated constraint as a `RelationError`
naming it, so a wallet can run them on its own transitions. `state_transition` holds
the five account transitions (genesis, update ledgerState, ratchet, incoming
coin, outgoing coin); `prepare_sigil` holds the spec's PrepareSigil and
`verifySigil`, `coin` the coin proof, and `exclusion` and `publication` the
evidence checks they share. The relations hold only the checks a proof system
will arithmetize. The claimed record they check is built by an `AccountRecord`
method (`send`, `receive`, `update_ledger_state`, `ratchet`), which the ledger-state
and ratchet relations also build their expected record with; the wallet reaches
each through the `AccountState` method of the same name, which moves the state
to that record in place, adding its coin to the coins and to the trees the state
keeps over them, and returns the witness the relation takes (the sent coin, or
the absence proof the receive was inserted under); `AccountState::undo` returns
it to the record before. The state also supplies the other witnesses
(`received_absence`, `sent_opening`). Everything else belongs to
the wallet and its services: the handoffs and the pending coin a payee completes
(`claim::coin`), signatures, receipts, validator attestations, vRPC responses and
the mailbox key.

The relations are the proof system's seam, the trait `AccountProver`: one prove
method per relation (`genesis`, `update_ledger`, `send`, `receive`, `ratchet`,
`prepare_sigil`, `coin_proof`) and one decide method per statement
(`verify_account`, `verify_prepared`, `verify_coin`). Its associated types are
the proofs `AccountValidityProof`, `PreparedSigil` and `CoinProof` carry, and
those statements, with `Account`, `PendingCoin`, `CoinHandoff`,
`WithdrawalClaim` and the wallet, are generic over the prover with `Mock` as
the default. `Mock` checks each relation in the clear and returns stub proofs;
a real prover implements the trait instead. A relation that consumes a
predecessor statement decides it with the same prover.

A prover in another crate implements the trait with public API alone
(`crates/core/tests/external_prover.rs` wraps `Mock` in a newtype this way).
`Account::from_transition` builds a transition's result from the claimed
state, its opening and the prover's proof; `Account::blind` is the
predecessor commitment's opening, a private witness; on
`AccountValidityProof`, `relation()` is the prover's proof, `anchor()`,
`sent_root()` and `finalised_index()` the stub's legacy metadata, and
`with_relation` carries a statement over to another prover's proof type.
`PreparedSigil`, `CoinProof` and `CoinWitness` have public fields, and
`CoinProof::opens` is the hash-only opening check a coin decider makes.

Publication-gap arithmetic uses checked subtraction throughout: an exclusion
endpoint at `u64::MAX` is rejected rather than panicking or wrapping in release.
`prepare_sigil` derives that endpoint from an authenticated, bounded history
ordinal and carries it in its statement; the arithmetic check also protects
standalone helper callers.

**The consensus window `B` is a public input to the relations.**
The prover holds it (`Mock { uniqueness_window }`), so no relation takes it as
an argument. Account, prepared-sigil and coin proof decisions check the
statement's `uniqueness_window` against the prover's. Each transition decides
its predecessors with that same prover. Preparation
uses it to check that the authenticated exclusion snapshots cover the range
continuously. Finalisation uses it to check the distance from the exclusion
endpoint to publication. The wallet and `WalletService` decide with the
wallet's prover, which the `Mock` constructors build from the network's or
keyfile's window and `Network::check` matches to the network's. The node's
bridge (`Bridge<S, P = Mock>`) holds one prover, built once when it opens
(`Mock` from the node's consensus window, or any prover through
`Bridge::open_with_prover`, which awaits the ledger's lock to read the window
from the ledger it is given, so the two cannot disagree), and decides claims on submission
(`WithdrawalClaim::verify`) and completes and decides pending coins on
settlement with it. Independently of that prover, the bridge requires every
handoff's `uniqueness_window` to be its ledger's consensus window, at
admission and at settlement. It keeps the coin proof it completed for a
settled pending coin, and refuses to open a claim log holding a claim, or such
a completed proof, its prover cannot decode or does not decide under that
window (the node exits 78, and its systemd units do not restart it); it decides both again before any payout. The statement equality is executable in Rust. The proof markers
are stubs, so cryptographically enforcing the window inside a recursive proof
still requires the proof backend.

`prepare_sigil` also requires the sigil's signed anchor to equal `ℓ_t`,
the exclusion endpoint. The prepared statement's public verification repeats
this equality even while recursive verification is stubbed. Thus `A ≤ B`
guarantees that an admitted publication can use the original preparation,
and receiver expiry uses the same anchor as sender recovery. Older or newer
sigil anchors are rejected; the account anchor remains private.

The publication check matches the sigil's published fields to the compact
inclusion leaf: key, commitment, anchor and public nonce
(`SigilInclusion::matches_published`). It reads no signature. Every
caller that runs a relation over a publication first matches the signed
sigil to it, BIP340 signature included (`InclusionResponse::matches_sigil`),
so a different response scalar cannot open the same leaf: `Wallet::ratchet`,
`Wallet::coin_proof`, `PendingCoin::complete` (so every pending-coin
completion, the wallet service's and the bridge's included) and the bridge's
settlement.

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
of what the account already held. The relations take the protocol objects,
not the vRPC responses that carry them: the exclusion check takes the
`RangeNonInclusion` with the root it is checked under, and the publication
checks take the `SigilInclusion` (record, block-tree path and block), whose
`verify` checks it under a root its caller names. A response's own `verify`
is the same check under the root the response names, and neither involves a
signature. Whether a root was ever signed is the wallet's
question, settled out of circuit with the validator (`crates/core/src/validator.rs`). The genesis leaf gives a new wallet
a root from which it can verify extension. Consistency alone does not establish
consensus validity; the [validator trust boundary](status.md) still applies.

Each account transition produces an `AccountValidityProof` whose statement
carries the complete output commitment and the output's latest `ledger_state`.
The commitment uses the transition's output state and private blind. The
backend proof representation is internal. The recursive verifier is currently
a stub. The Rust `Account::verify` check decides the proof with the prover
(`verify_account`, which compares the statement's `uniqueness_window` with the
prover's window) and compares the statement's `ledger_state` and the existing
`anchor` and `sent_root` metadata with the input state. It does not open the commitment, because the
demo `mint` changes the balance without a transition.

In real PCD, an account transition must prove that both public statement
fields describe the same output state. A successor that takes an account
proof must recursively verify it and check that its private input state and
blind open the certified commitment and agree with the certified `ledger_state`.
`PrepareSigil` must use that same state to open the signed sigil commitment.
The two commitments may use different blinds. `Ratchet` takes the prepared
proof as its recursive predecessor and must open the commitment from that
proof's exact sigil to the Ratchet input state.

The Rust implementation already opens the sigil commitment in `prepare_sigil`
and `ratchet`. Preparation checks the key and exclusion range and exposes the
sigil, exclusion root `ℓ_t` and its ordinal, and the sent root and count in
`PreparedSigil`. Its private history proof shows `state.ledger_state ≼ ℓ_t`.
Ratchet keeps the existing `Account::verify` sanity check, opens the input state
against the prepared sigil, checks `ℓ_t ≼ ℓ_pub` and publication of that sigil,
and constrains the output state. A payee uses the prepared proof, publication,
and a sent-coin opening to complete the coin proof when the sigil lands. The
account proof stays with the sender. When a relation needs the account anchor's
position, a proof locates the anchor root's newest block.

That position is used as an ordinal in the history of the exclusion endpoint
`ℓ_t` (`check_exclusion`, through `RangeNonInclusion::verify`), which checks
the anchor block against the anchor root alone and takes no consistency proof
from the anchor to `ℓ_t`. It rests on an invariant of every valid account
state: `anchor` is a prefix of `ledger_state`. Genesis sets them equal,
Ratchet sets both to the publication root, and the other transitions leave
`anchor` alone and only extend `ledger_state`. `prepare_sigil` proves
`ledger_state ≼ ℓ_t`, so the anchor is a prefix of `ℓ_t` and its newest block
has the same ordinal there.

`genesis` checks an account's identity against its anchor and genesis
`pubkey` (with the salt as witness), and `check_advance` carries `identity`
forward unchanged, so every later state is bound by that one check. An
account's first publication is an ordinary `ratchet`.

The wallet runs these checkers on its own transitions (`Wallet::advance` in
`crates/wallet/src/wallet.rs`) and persists the account proof each returns.

## Proof boundary

`TxProof`, the relation proof markers, `PrepareSigilProof` and
`CoinRelationProof` have stub verification. Hash derivations, sigil commitment
openings, Merkle/MMR checks and transition constraints execute in Rust. The
recursive verifier must authenticate the proof statements, and its circuits
must enforce the complete predecessor-state openings in the
[spec](spec.md#account-proof-binding). Callers verify validator signatures
outside the relations.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.
