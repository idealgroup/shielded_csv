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

Relations thread an `Account { state, proof }` forward — each recursively
verifies the prior `proof` (the stub) and returns its own. The proof's public
inputs are the state's `anchor`, its sent-coins root and its finalised index;
every relation carries all three (`genesis` sets them, `ratchet` moves the
anchor and the index, `outgoing_coin` moves the root, the rest pass
them through) and `Account::verify` holds each equal to the state's field,
the stand-in for the in-circuit constraint. They are public to the next
proof only — a transition, or `prepare_sigil`, which verifies the account
proof of the state a sigil commits to, checks the sigil's key and commitment
and the exclusion range, ties the state's ledger history to that range's
endpoint, and exposes a `PreparedSigil`: the sigil, the
exclusion root `ℓ_t` and its ordinal, and the state's sent root and count.
That statement is the predecessor of the sender's `ratchet`, whose
`check_advance` opens the sigil's commitment against the input state, runs
`verify_sigil` and constrains the output state, and of `CoinProof::prove`,
which runs `verify_sigil` and opens a sent coin below the count — so a payee
holding a `PendingCoin` completes the coin proof once the sigil lands, and
never holds an account proof. Where a relation needs the anchor's place in
history — the start of the next exclusion range — it takes a proof locating
the root (its newest block, opened under it), never a number.

The private history proof in `prepare_sigil` closes the account-to-publication
chain: `state.ledger_state ≼ ℓ_t ≼ ℓ_pub`. A state that received value on a
different history cannot prepare a payment for publication on this one.
The prepared statement is unchanged and reveals no additional account fields;
this check still relies on complete-state recursive binding, which remains a
stub in the implementation.

`genesis` checks an account's identity against its anchor and genesis
`pubkey` (with the salt as witness), and `check_advance` carries `identity`
forward unchanged, so every later state is bound by that one check. An
account's first publication is an ordinary `ratchet`.

The wallet runs these checkers on its own transitions (`Wallet::advance` in
`crates/wallet/src/wallet.rs`) and persists the `Account.proof` each returns;
`wallet::tests::a_wallet_satisfies_the_whole_relation_chain` also drives one
real wallet through all five in order, each relation's output feeding the
next, and ends by asserting the chain's account equals the wallet's own state.
`an_account_funded_by_a_deposit_satisfies_the_whole_relation_chain` does the
same for an account whose first coin is a deposit.

**The outgoing relation checks no tag derivation.** The spec leaves `coinTag`
to the sender, so `outgoing_coin` checks the debit and the leaf and nothing
about how the tag was chosen; `claim::coin::coin_tag` is this wallet's policy.
A `Coin` carries no anchor, so the spec's "check that `c.anchor` is unset" is
the type's shape.

**The coin proof has the spec's two cases under one statement.** `CoinProof`
is a public `CoinStatement` — the `ReceivedCoin` (coin ID, value, recipient,
anchor) with the sent-coin accumulator `(R, N)` its leaf opens under — and a
`CoinWitness`. Each case derives the ID from the leaf's tag under its own
domain (`send_coin_id`, `deposit_coin_id`), so the two never share an ID.
`CoinProof::verify` checks the witness against its case and the statement
against the witness, and the receive relation reads the statement's coin
alone from then on, so an opaque proof could replace the witness without
touching anything downstream.

- **Account** (`CoinProof::prove` over an `AccountCoinWitness`): the prepared
  sigil verifies, `verify_sigil` places it under `ℓ_pub`, and the outgoing leaf
  opens below `N` under the `R` the prepared sigil exposes. The proof carries
  only the leaf, its index and opening (`CoinOpening`), which `verify`
  re-opens; the prepared sigil and publication evidence stay with the prover,
  behind the stub.
- **Deposit** (`CoinProof::prove_deposit` over a `DepositCoinWitness`): the
  ledger root `ℓ` a block's deposit account was built on, the block's deposit
  outputs in order, the coin's index, the publication root `ℓ_pub` and the
  deposit sigil's `InclusionResponse`. `verify` rebuilds the deposit account
  (`claim::deposit::DepositAccount`), so the record the publication proof must
  place in the newest block under `ℓ_pub` — the deposit key `H(0x2f ‖ ℓ)` as
  nullifier, `cm(Σ_dep)`, `ℓ` as anchor, the absent nonce and the consensus
  publisher constant (`deposit_sigil_record`) — is a function of the witness,
  all of it tagged Keccak hashes. A deposit list other than the one consensus
  recorded has no sigil in any block. It checks the coin is the indexed
  deposit's leaf and its value in range, and involves no prepared sigil and no
  exclusion proof. `(R, N)` are the deposit account's sent root and count. The
  whole witness travels with the proof and is rechecked in full.

Both cases time the coin at `ℓ_pub`, and `CoinProof::anchor_is_attested` is
the receiver's out-of-circuit check on that time. A deposit is credited on
the same terms as a payment. The spec's coin proof hides which case was
proved and the leaf's tag; this witness is plaintext and does not.

## Proof boundary

`TxProof`, the relation proof markers, `PrepareSigilProof` and
`CoinRelationProof` have stub verification. Hash derivations, Merkle/MMR
openings, and output-state assertions execute; recursive proof soundness is
not implemented. Validator signatures are checked by callers outside the
relations. The [spec's complete-state binding](spec.md) is a stronger
requirement than the three exposed fields in the current stub.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.
