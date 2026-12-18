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

- `state_transition` holds the seven account transitions, one module each:
  `genesis`, `exclude` (with its witness `Exclusion { to, chain, tiles }`, three
  tiles a step, `Exclusion::padded` repeating the first tile for a shorter
  step), `disprove` (bounded invalid-tag folds), `outgoing_coin` (Send,
  sixteen slots), `ratchet`, `incoming_coin`
  (Receive) and `deposit` (ReceiveDeposit, with its witness `DepositCoin {
  ledger, deposits, coin, opening, inclusion }`: the ledger `ℓ` and deposit tree
  `(R, N)` the deposit sigil is recomputed from (`claim::deposit`), the coin and
  its path, and the sigil's inclusion in its block, the newest of the coin's
  time; `DepositCoin::check` checks it from public data), plus `check_mint`,
  the test fixture's unbacked issuance, which only `Mock` proves. ReceiveDeposit then
  runs Receive's one credit (`incoming_coin::credit`) with the coin's ID
  `H_DEP(seed)`.
- `prepare` holds the prepare proof: `PrepareWitness::{Sigil, Finalised}` is
  its bit `f`, `PrepareStatement::{Sigil, Finalised}` the preimage of the one
  digest it states (`H_PREP(H_AUTH(d ‖ t) ‖ R ‖ N_le64 ‖ excl ‖ form)` or
  the finalisation leaf `H_FIN`). `Prepared { statement, uniqueness_window,
  proof }` is the proof a sender hands over.
- `landing` holds `next`, the check shared by Ratchet and prepared coins.
  Its `Landing { inclusion, published_at, rest, prefix }` witnesses the
  sigil's position relative to the excluded point.
- `coin` holds `SentCoin { prepared, coin, opening, landing }`, a coin: a
  prepare proof with the coin's leaf, its path in the pending tree the proof
  states and, for a prepared sigil, its publication. `SentCoin::check` is the
  one check of a coin and returns its time; the wallet runs it before proving
  Receive, Receive runs it, and the bridge runs it in place of proving anything.

`Chain::{Extends, Within}` is the witness bit of the spec's `newer`: the order
of two ledgers on one chain, with the one prefix proof from the older to the
newer. Exclude and Receive take one.

The relations describe the checks the proof system arithmetizes. The claimed
record they check is built by an `AccountRecord` method (`send`, `receive`,
`receive_deposit`, `exclude`, `disprove`, `ratchet`, `mint`). The relations
use the same methods to build the expected record. The wallet reaches each
through the `AccountState` method of the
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
method per transition (`genesis`, `mint`, `send`, `exclude`, `disprove`, `ratchet`,
`receive`, `receive_deposit`) and one for the prepare proof (`prepare`), and one decide method per
proof kind (`verify_account`, `verify_prepared`). Every prove method takes a
caller-supplied 256-bit `seed`, the one seed the prover's randomness is
expanded from; `Mock` ignores it, tests pin it, and the wallet draws it from the
OS. Its associated types are the proofs `AccountValidityProof` and `Prepared`
carry, and those statements, with `Account`, `SentCoin`, `PendingCoin`,
`CoinHandoff`, `WithdrawalClaim` and the wallet, are generic over the prover
with `Mock` retained as a type default for the existing wire schema.
Only test builds can construct a Mock prover. It checks each relation in the clear and returns
stub proofs: its account proof names the transition that made it, and its
prepare proof holds the digest it states. The experimental `MorpsProver`
implements the same trait, proves and verifies the recursive statements, and
refuses `mint`. A relation that consumes a predecessor statement decides it
with the same prover.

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

**The consensus window `B` is a public input to the relations.** The
network configures the prover with the window. Account and prepare proof
decisions compare the statement's `uniqueness_window` with the prover's.
Exclude uses it for tile spacing and `next` uses it for the distance from
the excluded anchor to publication. The bridge verifies handoffs with its
configured prover on admission and again before payout, and checks their
window against its ledger. It also refuses a claim log containing proofs
its prover cannot decode or verify under that window.

Genesis binds the account ID to its genesis ledger, first nullifier digest
and first MAC key commitment. `AccountRecord::genesis` takes the current key
key slot from index 0 and the next slot commitment from index 1.
Every later transition preserves the account ID. The complete account
commitment opens to its core, excluded point, ledger state and in-block
mode. The core includes the keys and coin state under the blind. This lets
the owner advance exclusion or disproof without changing the signed core.

Exclude moves the account anchor through three window tiles. A tile where
the nullifier is absent resets the running head `q` to zero. Where the
nullifier is present, the tile's authenticated list head must equal `q`.
Disprove opens the current key slot's MAC key and folds only entries with
invalid tags under that key. It can fold complete earlier blocks into `q`
or, starting at the owner's own pair in a landing block, fold entries ahead
of that pair into the segment `x`. Exclude authenticates complete prior
folds through the window. The landing check authenticates the segment for
the owner's block. See the [MAC-authenticated sigil design](shielded-csv-sigil-mac.md).

Prepare with `f = false` requires the account anchor to equal its ledger
state and the MAC key to open the current slot. It constructs the entry
`(d, t)` for the chosen sigil anchor. The wallet normally chooses the
current account anchor for a new sigil. If it advances exclusion to handle
competing entries, it can keep the original sigil anchor and produce a new
prepare proof for the same pair. The proof commits to the pending tree, the
excluded point and form `first` (0) or `within` (1).

The landing block must be newest in `published_at`, which must extend
the excluded point's anchor by at least one and at most `B` blocks.
`next` reads an authenticated list head from an ordinary published-sigil
leaf. At form `first`, the segment starts at the prepared pair and hashes
over the supplied tail. At form `within`, the proof already binds the
complete segment at `x`. The opened head must equal
`H_OCC(q ‖ segment ‖ ordinal_le64)`. This checks that the prepared pair
follows the excluded head and any entries the proof already handled inside
the block. It reads neither a Schnorr signature nor a MAC key.

Ratchet decides the account's own prepare proof, runs `next`, opens the
sigil core and nullifier to the finalised state and checks the next slot
against the new current slot. It appends the pending finalisation, clears
the pending tree, resets the excluded point to `(0, published_at, 0)` and
sets the ledger state to publication. Prepare with `f = true` opens an
existing finalisation from the current account and states its leaf. Coins
with this proof need no separate landing. `Wallet::coin_proof` makes it
from the current account when needed.

**Validator authentication is external to the relations.** Exclude opens
its tiles under the ledger it advances to and proves consistency with the
account's ledger state. Landing proves consistency from the excluded
anchor to the publication ledger. Receive orders the coin's time against
the account's ledger state. These hashes establish consistency. Wallet
callers check leanXMSS validator attestations for roots they rely on.

## Proof boundary

The account statement commits to the complete output state under the
transition's blind. The prepare statement has its own digest.
`Account::verify` calls the configured prover and checks that the
commitment opens to the supplied state and blind. Mock account and prepare
proofs are stubs that do not authenticate a transition chain. On a MORPS
network, the verifier checks the corresponding cryptographic proof under
the network's key family and configured window. These verifications and
deterministic witness tests do not constitute a cryptographic audit.

When adding a constraint, keep a valid transition and a rejected violating
witness in the existing module tests. Use the
[spec review skill](../.agents/skills/glass-spec-review/SKILL.md) for a scoped
constraint-to-code comparison.

## MORPS implementation

The adapter is in `crates/morps` and the circuits are in
`crates/morps-scsv`. See [MORPS](morps.md) for layouts and
[implementation status](status.md) for the proof and release boundaries.
