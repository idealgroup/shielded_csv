# Implementation status and spec differences

This is an experimental demo: unaudited, incomplete, and unsuitable for real
money. Compare implementation behavior with the [protocol specification](spec.md).
The list below is an implementation guide, not an exhaustive conformance or security audit.

## Implemented checks

- The block-structured history MMR, window SMT, per-block sigil tree, Keccak
  commitments, BIP340 verification, and Merkle/MMR openings are executable.
  MMR roots bind their leaf count, so the block ordinals proofs name are
  bound by the signed root. All ledger shapes maintain the same root. Persistence has checkpoint/reopen
  and crash-recovery tests. See [consensus](consensus.md).
- The account relations check concrete witnesses and output states in Rust,
  and the wallet runs them on its own transitions and keeps the account proof
  they return.
  Amount checks use `MAX_MONEY` and checked arithmetic. Received coins occupy
  an SMT keyed by coin ID, derived by the coin proof from the sender's tag
  under the send or deposit domain; sent coins occupy an append-only MMR with a
  `finalised_index`. See [relations](relations.md) and [coin formats](protocol.md).
- The spec's prepared sigils: `finalise` proves `PrepareSigil` over the
  sigil it signs, and once the receipt is held the sender hands each payee a
  `PendingCoin` (prepared sigil, coin opening, receipt) and may go offline.
  The payee keeps it and completes the `CoinProof` itself once the sigil
  lands (`PendingCoin::complete`, the spec's account coin case: `verify_sigil`
  plus the opening below the exposed sent count), without the sender's
  ratchet; the sender's `coin_proof` after its ratchet is the same proof. The
  publication root supplies the coin's time. The receiver verifies the
  opening, recipient, absence, and history tie. `CoinCode` alone cannot
  credit a receiver. The wallet records ratcheted keys and refuses a keyfile
  whose rotation index differs from that count.
- `prepare_sigil` checks a private MMR consistency proof from the committed
  state's `ledger_state` to the exclusion endpoint. Combined with the
  publication consistency proof, this binds the sender's entire ledger view
  to the coin's publication history; checking the account anchor alone would
  leave received value from another history unbound. The prepared statement
  and physical formats are unchanged. Root authentication remains external,
  and recursive proof verification remains a stub.
- Prepared sigils bind the signed sigil anchor to the exclusion endpoint.
  Receivers authenticate that endpoint before persisting a pending handoff,
  retain replacement candidates separately, and drop only the candidate whose
  expiry or refusal was established. Incoming storage has count, per-coin and
  byte limits. Landed handoffs bypass a full queue after the same publication
  and history checks; unlanded overflow remains retryable without marking
  courier entries seen.
  Delivery is independent of confirmation progress. An online sender sends the
  completed proof after ratcheting even if its pending handoff was delivered;
  a persisted flag tracks that second delivery and retries after reopening. Recursive verification
  remains a stub; these checks do not establish payment security.
- Nodes, `WalletService` and the CLI refuse a maximum anchor age `A` above the
  uniqueness window `B`: a sigil may land up to `A` blocks after its anchor, and
  the wallet cannot ratchet one landing more than `B` blocks after its stored
  range. See [consensus](consensus.md#system-parameters-and-the-two-windows).
- Historical replay is opt-in: fresh nodes with `scan_start_height` set replay
  from that inclusive height (`0` means DA genesis) before serving or publishing.
  With no origin configured they seed at the live tip, skipping earlier
  publications. Persisted nodes always resume their saved cursor; the sidecar
  pins the configured replay policy and origin.
  See [historical scanning](consensus.md#da-reorganisations-the-ledger-never-rolls-back).
- Publication metadata distinguishes individual sigil carriers from complete
  canonical block publication. Root-level lookups require the full ordered
  sigil set, orphaned locations are invalidated durably, and a public-input
  scan journal recovers the gap between ledger and index writes. Legacy index
  entries keep per-sigil locations without asserting whole-block availability.
- The spec's withdrawal flow, up to the L1 payout: a coin paid to a
  withdrawal commitment (`claim::withdrawal`), the claim handed to the node's
  bridge service as the pending coin with its opening, the bridge completing
  the proof from its own ledger, a paid set keyed by the leaf, the
  confirmation depth read from the publication index, and a recorded payout.
  Given a funded key (`[bridge] payout_secret`) the bridge also broadcasts the
  payout: one logged transaction per withdrawal, paying the script the value
  less its fee with the withdrawal key in an `OP_RETURN`. An ignored test runs
  the whole flow against a local `bitcoind -regtest`
  (`crates/cli/tests/regtest_withdrawal.rs`). See
  [wallet](wallet.md#withdrawals) and [API](../API.md#bridge).
- BOLT11 Lightning withdrawal destinations (amountless, or naming exactly the
  coin's amount, as LNURL-pay Lightning addresses hand out) use a separate typed
  commitment to the signed invoice. The invoice parser checks its signature,
  network and expiry without adding network access to core; the selected
  satoshi amount belongs to the coin's existing leaf. A Lightning payout
  requires a separately funded Lightning node, outbound channel liquidity,
  durable retry state and a preimage matching the invoice payment hash. It
  remains a trusted bridge payout after the configured L1 confirmation depth,
  with the same unbacked demo issuance and stub-proof limitations.
- Publisher bundles authenticate attribution, and ingest accepts only the
  configured publisher's bundles (under validator sequencing, only blocks the
  pinned validator signed, the validator being the publisher). The Bitcoin
  DA implementation can publish to Mutinynet, in the annex or in a commit-reveal
  witness (`da_publish`), and reads both; only the witness carrier is relayed
  by Bitcoin Core. The witness carrier is covered by offline tests; its chain
  round trip (`regtest_rpc_round_trip`, ignored by default) needs a local
  bitcoind. A local test pass does not prove a live-chain publication.

## Missing security and functionality

- **Recursive PCD remains a stub.** `TxProof` and relation proof markers do not
  cryptographically prove account validity. `Account::verify` compares three
  exposed fields (`anchor`, `sent_root`, `finalised_index`) and calls the stub.
  The spec requires a recursive proof bound to the **complete account state**.
  A valid coin opening or a signed ledger root does not supply this missing
  binding. See [the proof types](../crates/core/src/relations/state_transition/mod.rs).
- **Window consensus is not lifetime account validity.** The ledger enforces
  uniqueness within `B`. The wallet checks a range from its own account anchor;
  the publisher cannot authenticate a client-chosen account anchor without PCD.
  Tiled range evidence is an unbounded `Vec`; recursive folding into a fixed-size
  proof is future work. See [lifetime uniqueness](consensus.md#lifetime-uniqueness-range-non-inclusion).
- The spec's deposit case of the coin proof is executable
  (`CoinProof::prove_deposit`, `crates/core/src/claim/deposit.rs`): the deposit
  key, deposit account, deposit coin tag and deposit sigil are derived from a
  ledger root and a block's deposit outputs, and
  `Ledger::ingest_block_with_deposits` inserts the deposit sigil first in its
  block when given those outputs, under L1 sequencing. A receiver credits a
  deposit through the same `receive_proof` as a payment. See
  [relations](relations.md) and [coin formats](protocol.md#deposits).
- **No L1 deposit extraction, no backed L1 payouts, no fees.** Of the
  [spec's deposit flow](spec.md#deposit-flow), the per-block deposit account,
  the consensus-inserted deposit sigil and the deposit case of the coin proof
  are implemented, but nothing extracts deposit outputs from L1:
  `BRIDGE_SCRIPT` is undefined, no scanner parses bridge outputs and their
  `OP_RETURN` addresses, and the node's scan loop ingests blocks with no
  deposits, so no live ledger ever carries a deposit sigil. Only tests supply
  deposit outputs. The wallet has no flow that watches L1 for deposits to its
  addresses or builds the deposit proof itself; it credits one handed to it.
  The bridge records the payout a withdrawal
  earns, and broadcasts it only when given a funded key of its own: nothing
  backs the ledger's value, so such a payout spends whatever was sent to that
  key, for value that was minted, and the multisig that would sign is outside
  this demo (a single hot key signs). Payouts are not rolled back after a
  reorganisation, the fee rate is fixed at 1 sat/vB, and the wallet does not
  record the payout's txid; the bridge's API reports it. `mint` creates demo value without a deposit. **TODO:** remove `mint` once L1 extraction lands. Publishers have no accounts or fee-coin completion flow.
  Publisher attribution is present, but payment to that publisher is not
  implemented. A fee flow needs the recipient-completed coin proof below:
  the publisher is paid in the state its sigil commits to and must finish
  the fee coin's proof itself, from the prepared-sigil proof and its own
  publication, since the sender may be offline.
- **Deposit dust is unbounded.** The spec's deposit account holds every deposit
  of a DA block, so a recipient rebuilds an accumulator with one leaf per
  deposit in that block, and spam outputs to `BRIDGE_SCRIPT` grow it and the
  bridge's UTXO set at the spammer's L1 fee cost alone. No minimum deposit value
  is specified; the alternatives are a consensus minimum or one deposit account
  per deposit output at one sigil per deposit.
- **A consistency proof is as long as the history it spans.** It carries a
  hash for every block between its two roots, and the vRPC and the archive
  serve one over any gap: 32 bytes and a hash per block, for anyone who names
  an old root. The services can refuse past a bound (`MAX_CONSISTENCY_LEAVES`,
  answered `422`), but it is set to none, because a wallet crosses a gap in
  one proof or not at all. Receiving a payment chains the sender's anchor to
  the tip in one proof, so a bound would make every payment whose publication
  is older than it unreceivable until the sender ratchets and hands off
  again; an account bound to an old root (one made offline, or a gift, binds
  the genesis root) could not advance either. Bounding the proof needs a way
  for wallets to catch up in bounded steps first: intermediate roots they
  accept, or a proof that does not carry every leaf. Both are wire changes.
  Until then a long proof costs the node its bandwidth and one of four
  proving turns, not the ledger lock. The lifetime range proof from an old
  root has the same shape, one tile per `B` blocks, and is not bounded
  either.
- **DA reorganisations do not roll the ledger back.** The node detects a
  reorganisation from its scan trail and rescans from the fork point; ledger
  blocks from orphaned DA blocks stay, and rescanned bundles change nothing.
  The ledger is therefore the validator's scan history, not a function of the
  best chain: a separately scanning node can diverge after a reorganisation,
  and a fresh historical scan of the current DA chain may not reproduce a
  validator history that included orphaned blocks. Account rollback/migration
  across ledger forks remains future work.
- **Validator sequencing is partial.** The `sequencing = "validator"` mode
  sequences, signs and posts blocks and replays them from the DA layer (see
  [consensus](consensus.md#sequencing-modes)), but:
  - deposits and forced inclusion of sigils posted directly to the DA layer
    are future work, and bundles are ignored under this mode: the ledger's
    clock is its own block count, and nothing ties a block to an L1 height;
  - the minimum block time `T_L2` is the validator's own setting; no other
    node can check it;
  - the publisher and validator must run in one node: the validator is the
    publisher, with no key of its own beside the validator's, and signs
    receipts and blocks in-process; a separate publisher cannot submit to a
    remote validator;
  - until its batch lands, a block's only source is the validator: the
    explorer's `sequenced` and `posted` states, and every wallet's L2
    confirmation, rest on its word (see the spec's *Trust*), and nothing
    penalises withholding or equivocation;
  - a sent payment is ratcheted on, and its coin usually received, before
    its block reaches the DA layer, so history rows get the DA transaction
    only later: each ledger-state update looks the newest few unlinked rows
    up again (sent payments by nullifier, received coins by their time) and
    links them once the batch has landed and the node indexed it; a wallet
    that never updates again keeps them unlinked;
  - the only shipped config using the mode is the second demo node,
    [`deploy/glass_coins_l2.toml`](../deploy/glass_coins_l2.toml), on a
    network of its own (its own marker, keys and ports) beside the
    L1-sequenced demo.
- **Validator trust remains.** Wallets pin the validator key and authenticate
  roots outside the relations. Only the validator role holds that key: vRPCs
  and archives are keyless and anyone can run one, but every root a wallet
  relies on is still one that single key signed, whether the wallet fetched
  the signature or the serving node relayed it. A signature says the root
  was in the validator's history, not that it is current; freshness rests on
  the publisher's anchor check at submit. A root signature covers the
  [network identity](consensus.md#network-identity). A version or marker change
  gives a new identity, even if the validator keeps its signing key. Receipts
  bind to a network through the sigil's anchor.

  If an operator abandons a ledger and starts another with the same identity
  inputs, both histories have the same genesis root. Old wallets pass the
  network check and open without the browser's previous-network recovery
  offer. With the same validator key, signatures on abandoned roots still
  verify. A consistency proof can establish that one root extends another.
  A root signature alone cannot establish continuity. Clients still trust the
  validator to enforce consensus and avoid equivocation.

- **Coin proof statements and handoffs.** The spec's account coin proof
  exposes the coin's public fields, the sent-coin descriptor and length, and
  the publication root. The spec's MMR descriptor includes its peaks. The
  implementation sends a count-bound bagged root and the count. Both pending
  and completed handoffs carry the coin's index and opening so the receiver
  can redo the hash-only membership check. The pending handoff also carries
  the prepared sigil with the signed sigil, exclusion root and its ordinal.
  Recipients can compare the sent-coin commitment, count and publication root
  to recognise coins proved under the same finalisation. Across finalisations,
  a matching subtree hash that recipients can see or reconstruct at the same
  position is evidence of shared sent-coin history. A pending coin's receipt
  is a promise checked under a pinned key. Publication evidence comes from
  the ledger. Anyone can sign a demo receipt because the demo publisher's
  secret key is public.

## Deliberate differences and unresolved work

| Topic | Current implementation | Spec / next decision |
| --- | --- | --- |
| Ephemeral keys | BIP32 children derived from `(seed, ID accumulator, index)`, the genesis key included | Spec requests freshly sampled keys; retain this difference explicitly until key generation is changed |
| Coin tags and IDs | Implemented: the outgoing leaf is `(coinTag, recipient, value)`, the coin proof derives `coinID` under `H_send` or `H_dep`, and the receiver keys `receivedCoins` by it. The tag is this wallet's `coin_tag` over the post-debit state, index, recipient and amount; no relation checks it | Spec leaves the leaf's `coinTag` to the sender |
| Coin proof witness | The proof's `CoinWitness` travels in plaintext beside the statement: the leaf with its tag, index and opening for an account coin, or the block's whole deposit list for a deposit. A receiver that looks sees which case was proved | Spec keeps the witness inside the proof, under one verification key for both cases |
| Deposit sigil leaf | `H(0x25 ‖ P_dep ‖ cm(Σ_dep) ‖ ℓ ‖ 0^32 ‖ consensus_publisher)`: the ordinary `(sigil, publisher)` leaf with 32 zero bytes in the nonce slot for `⊥` and BIP 341's NUMS x-only key in the publisher slot | Spec writes the sigil as `(P_dep(ℓ), cm(Σ_dep), ℓ, ⊥)` and fixes no leaf encoding for `⊥` or for a sigil with no publisher; this is the implementation's choice, and consensus format |
| Publication lookup | `/inclusion/{nullifier}` returns the first matching stored publication | Spec lookup also takes the prepared sigil's exclusion endpoint and returns the first publication after it; the endpoint has no root parameter |
| Address keys and courier messages | Implemented in the wallet, node and core: addresses commit to a key `H_addr(Q, H_bid(id, r))`, and requests carry the opening, a nonce and a signature; mailbox list, read and delete are signed, one batch request lists many mailboxes, and list responses are sealed; every courier message is an HPKE envelope, base mode for introductions and recoverable handoffs, optional HPKE-authenticated handoff attribution, and authenticated control messages scoped to one contact; the wallet has a public card (rotatable), introductions with accept and dismiss, per-contact cards, contact updates (strictly later times, applied once, durable rotation retries and courier changes while awaiting peer confirmation, earlier cards kept for verifying attribution, courier-only changes keeping the card, a fresh card only on request, a fresh update to every contact after a restore, due per contact, and to one that accepts an introduction; requests, cancellations and updates open under the contact's current card, with exact applied rotation replays under the previous key accepted solely for re-acknowledgement), signed requests between contacts with cancellation and persisted tombstones (cancellations kept per contact) that also delete the entry from the courier, and a handoff that tells a contact who paid when the user opts in; the keyfile and backup record the issued count and which addresses are the public and contact cards, and a restore collects two addresses beyond the count at courier routes known to the backup and can receive attributed handoffs there without the original contact assignment; a card may name no courier (pay directly only, no messages); each contact's mailboxes are also collected at the courier its last card named, and an unopenable entry on a contact's mailbox is retried by later pulls | Remaining gaps: the backup records no deposit addresses, because the wallet issues none, so a wallet that gains deposit addresses must exclude them from collection; a pending coin credited later and a stored history row do not name an authenticated payer (only a coin credited at once does, `Received::from`); a wallet collects at its own courier (not required), the one set for its contacts, the one a contact's cards name and its session's collection couriers, which name nothing in a card, and a card left at a courier the wallet has since left is no longer collected there. A card-rotation acknowledgement can end collection at the old courier before the peer reads a later courier-only update. Contacts cannot yet be deleted or have a card edited by hand; the wallet sends a fresh update only after a restore, a courier change or the user's request |
| Range proof naming | A lifetime range's per-window proofs are "tiles" (`RangeNonInclusion::tiles`, `tile_source`, `Checks::tiles`, the "N tiles" the CLI and web wallet print), after the `B`-grid the vRPC cuts them on | The spec calls them SMT snapshots. Rename to `snapshots` (the verb forms to "cover"); it touches about 20 files of code and docs with no wire or behaviour change, so it waits for a quiet moment rather than riding along with a protocol change |

The specification already specifies the received SMT, immutable sent accumulator with
a finalised watermark, proof-supplied coin time, the hash-bound genesis key,
history MMR genesis leaf, and archive publication serving. These are not open divergences.
Nor is the wallet's choice of coin tag (`claim::coin::coin_tag`): the spec leaves
the tag to the sender. A wallet that reuses a tag towards a payee loses the
later coin, since the receiver credits one coin per ID, and a tag a third party
can predict lets them pre-empt the coin by sending it first, which is why this
wallet's tags hash the account's private state.

Archive storage still involves a deliberate tradeoff: it keeps 160-byte sigil
records (nullifier, commitment, anchor, public nonce, publisher) plus block
metadata so it can reconstruct publication proofs from a nullifier alone. A
64-byte `(nullifier, leaf_hash)` log would require the requester to supply the
missing preimage. Revisit only if disk pressure or settled proof query patterns
justify giving up recovery from a nullifier-only request.
