# Implementation status and spec differences

Shielded CSV is experimental, unaudited software for test funds only. Demo
`mint` issuance has no BTC backing. Compare implementation behavior with
the [protocol specification](spec.md).

## Implemented checks

- The fixed-depth 4-ary trees laid out as [MORPS](morps.md) opens them (the
  history, the window, the per-block sigil tree, an account's pending, finalisations and
  received trees), the proven and unproven SHA3-256 hash families, BIP340
  verification, Merkle openings and prefix proofs are executable. Ledger roots
  bind their leaf count, `H_LEDGER(root ‖ N)`, so the block ordinals proofs
  name are bound by the signed root. The tree depths are enforced as limits:
  ingest refuses sigils past a block's sigil tree or the window, and an account
  step past one of its trees is refused with a typed error. All ledger shapes
  maintain the same root. Persistence has checkpoint/reopen and crash-recovery
  tests. See [consensus](consensus.md).
- Account proofs state the complete output-state commitment. Prepare
  proves a pending sigil as `H_PREP(H_AUTH(d ‖ t) ‖ R ‖ N_le64 ‖ excl ‖ form)`
  or states an existing finalisation leaf `H_FIN`. Sends append sixteen
  slots to the pending tree. Ratchet appends a finalisation and rotates
  the key slots. Received coin IDs occupy an indexed tree. Amount checks
  use `MAX_MONEY` and checked arithmetic. See [account relations](relations.md).
- An ordinary sigil carries a 16-byte MAC tag and its anchor's leaf count.
  The verifier reconstructs the anchor root from its history. Admission
  verifies the BIP340 signature and accepts distinct `(d, t)` pairs under
  the same nullifier. Exclude advances through window tiles where the
  nullifier is absent or the authenticated list head matches the account's
  disproved head. Disprove folds entries with invalid tags under the
  current key. See [protocol formats](protocol.md).
- A pending coin carries the prepare proof, coin opening, signed sigil
  and receipt. The payer can go offline and the payee completes it if
  the pair lands next after the prepared proof's excluded point. The
  wallet and bridge reject a handoff whose sigil lands behind an
  earlier entry its proof has not handled. When earlier tags are
  invalid, the payer can advance disproof and prepare the same sigil
  again. The wallet resends updated courier handoffs after saving that
  progress. After Ratchet the sender can also deliver a finalisation
  proof, which establishes the coin without another landing proof.
  The receiver verifies the coin opening, recipient, absence and
  relation to its history. `CoinCode` alone cannot credit a receiver.
  Receivers keep distinct replacement candidates and apply expiry or refusal
  to the affected candidate. Incoming queues enforce count and byte limits.
  An online sender persists and retries delivery of the finalised coin.
- The signed sigil anchor and the prepare proof's excluded anchor serve
  different checks. The node enforces the sigil's maximum anchor age
  `A`. The shared landing check bounds publication to at most `B` blocks
  after the excluded anchor. Node and wallet configurations require
  `1 ≤ A ≤ B`. See [consensus](consensus.md#system-parameters-and-the-two-windows).
- Under L1 sequencing the publisher signs the full submission with
  BIP340. Under validator sequencing the validator signs the pair with
  its leanXMSS service key, which also signs roots and blocks under
  distinct domains. The wallet checks the receipt under the mode's
  configured key. Validator authentication and history checks establish
  the roots the relation witnesses may rely on.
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
- The wallet learns the bridge's key from the bridge. The spec has the wallet
  verify an acknowledgement under its pinned bridge key
  ([spec](spec.md#withdrawals)); as built, a wallet is configured with the
  bridge's address alone, reads the key (and the Lightning payout service's
  URL) from the bridge's unsigned `GET /status`, and keeps it with each
  withdrawal from before the coin is made. Later acknowledgements are checked
  against the kept key, but the first answer is trusted to the address's
  transport ([wallet](wallet.md#withdrawals)).
- Lightning is paid through the Lightning payout service (`glass lightning`), not the bridge:
  a wallet pays the service's standing request as an ordinary Glass payment,
  with the payout's instructions as the coin's note, and the
  service pays a BOLT11 invoice or a Lightning address from its own LND node
  once it holds the coin preconfirmed, or returns the coin to the wallet's
  refund request. The service's operator is trusted with the coins in between;
  the wallet calls a payment paid only when the preimage the service reports
  hashes to the invoice's payment hash. It needs a separately funded Lightning
  node and outbound channel liquidity, and carries the same unbacked demo
  issuance and proof limitations described here. See [wallet](wallet.md#lightning-payments)
  and [API](../API.md#lightning-payout-service).
- Publisher bundles authenticate attribution, and ingest accepts only the
  configured publisher's bundles (under validator sequencing, only blocks the
  pinned validator signed, the validator being the publisher). The Bitcoin
  DA implementation can publish to Mutinynet, in the annex or in a commit-reveal
  witness (`da_publish`), and reads both; only the witness carrier is relayed
  by Bitcoin Core. The witness carrier is covered by offline tests; its chain
  round trip (`regtest_rpc_round_trip`) and a publication from an address
  holding thousands of small outputs
  (`regtest_publishes_from_a_dusted_address`), both ignored by default, need
  a local bitcoind. A local test pass does not prove a live-chain publication.
  Every transaction for one requested landing spends one anchor output, so at
  most one confirms; replacements are re-signed at the publication's fee
  rate. A pending reveal can have its fee raised on a bitcoind backend
  (`fee_bump_blocks`), by a replacement reveal of the same commit; its
  regtest test (`regtest_bumps_a_stuck_reveal`) is ignored by default, and
  no bump has run on a live chain, and a record whose anchor is lost stalls for the operator.

## Missing security and functionality

- **Proofs are experimental.** Mock checks the relations in the clear
  and returns stub account and prepare proofs. A Mock proof does not
  authenticate a transition chain. On a MORPS network, the experimental
  adapter constructs and verifies recursive proofs under the configured
  family key and consensus window. The node, CLI and browser wallet
  select the configured backend, and on a MORPS network nothing falls back
  to Mock: `Bridge::open` and the `WalletService` Mock constructors refuse
  it, the browser wallet reads keyfiles with MORPS, and a gift's keys are
  derived without a proof (`AccountKeys`). The MORPS adapter refuses `mint`. The
  node's bridge verifies handoffs under its configured prover and checks
  their window against its ledger. See the [proof boundary](relations.md#proof-boundary).
  Running relation and proof tests does not certify production security.
- **Window admission and lifetime validity have separate checks.** The
  ledger rejects repeated pairs within `B` and authenticates the order
  of competing entries. The account checks its history with Disprove,
  Exclude and the shared landing check. Validator root authentication
  remains external to those relations.
- **Deposits only at genesis, no backed L1 payouts, no fees.** Deposits are
  implemented for the [genesis deposit](spec.md#genesis-deposit) alone: a
  configured coin whose deposit sigil leads block 1, under both sequencing
  modes, credited by ReceiveDeposit (`relations::state_transition::deposit`),
  which funds the faucet. The [spec's deposit flow](spec.md#deposit-flow) from
  L1 (deposit extraction, a deposit account a block) is not implemented. The bridge records the payout a withdrawal
  earns, and broadcasts it only when given a funded key of its own: nothing
  backs the ledger's value, so such a payout spends whatever was sent to that
  key, for value that was minted, and the multisig that would sign is outside
  this demo (a single hot key signs). Payouts are not rolled back after a
  reorganisation, the fee rate is fixed at 1 sat/vB, and the wallet does not
  record the payout's txid; the bridge's API reports it. `mint` creates demo value without a deposit. **TODO:** remove `mint` once deposits land. Publishers have no accounts or fee-coin completion flow.
  Publisher attribution is present, but payment to that publisher is not
  implemented. A fee flow needs the recipient-completed coin below:
  the publisher is paid in the state its sigil commits to and must complete
  the fee coin itself, from the prepare proof and its own publication, since
  the sender may be offline.
- **Deposit dust is unbounded.** The spec's deposit account holds every deposit
  of a DA block, so a recipient rebuilds an accumulator with one leaf per
  deposit in that block, and spam outputs to `BRIDGE_SCRIPT` grow it and the
  bridge's UTXO set at the spammer's L1 fee cost alone. No minimum deposit value
  is specified; the alternatives are a consensus minimum or one deposit account
  per deposit output at one sigil per deposit.
- **A bridge payout is a deposit output as specified.** The spec defines a
  [deposit output](spec.md#deposit-coin) as an output paying `BRIDGE_SCRIPT` in
  a transaction with exactly one `OP_RETURN` whose data is a single 32-byte
  push. A payout, in the [spec's withdrawal flow](spec.md#withdrawal-flow) and
  as built (`crates/node/src/payout.rs`), spends from the bridge script, returns
  its change there, and carries one `OP_RETURN` with a single 32-byte push, the
  withdrawal key. Its change output therefore meets the definition. Once
  deposits exist, consensus would mint a deposit coin for every payout's
  change, addressed to the withdrawal key, which opens as no account's
  address, so the coin is unreceivable; and the audit that compares credited
  deposits with payments to `BRIDGE_SCRIPT` would count bridge change as
  inflow. Nothing is affected today, because deposits are not implemented and
  the demo does not support them. Before they are, either the deposit-output
  definition must exclude transactions that spend from `BRIDGE_SCRIPT`, or the
  payout marker must stop being a lone 32-byte push.
- **A lifetime range is as long as the history it spans.** It carries one
  tile per `B` blocks from the account's anchor, and the vRPC and the archive
  serve one over any gap. A prefix proof between two roots is fixed-size
  whatever the gap: two paths of the 16-level history tree, about 3 KB. The
  services can refuse a prefix proof past a bound (`MAX_CONSISTENCY_LEAVES`,
  answered `422`), but it is set to none, so a wallet can cross any gap in
  one proof; a caller can bound its own request (`?max_leaves=`), as the
  wallet does where it accepts only a short extension, when it checks a
  pending coin's publication against the anchor-age limit. An account
  dormant for `T` blocks folds its range in by `⌈T/(3B)⌉` Exclude steps.
  The wallet takes that range in pages of at most 1,023 tiles
  (`?max_tiles=`), so a catch-up has no length limit. Proving a stale
  pending sigil dead, and the Lightning payout service's check that its
  wallet is not an older copy, still take the range to a tip in one
  response, which the wallet's 16 MiB response limit bounds at about 5,500
  tiles, about 1.1 million blocks at `B = 200`
  ([wallet](wallet.md#client-root-update)).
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
    only later: publication refreshes and ledger-state updates look the newest
    few unlinked rows up again (sent payments by nullifier, received coins by their time) and
    links them once the batch has landed and the node indexed it; a wallet
    that never updates again keeps them unlinked;
  - the only shipped config using the mode is the staging site's,
    [`deploy/staging/glass_coins.toml`](../deploy/staging/glass_coins.toml),
    on a network of its own (its own marker and keys) on another host than
    the L1-sequenced demo.
- **Validator trust remains.** Wallets pin the leanXMSS service key and
  authenticate roots outside the relations. Only the validator role holds that key: vRPCs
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
  verify. A prefix proof can establish that one root extends another.
  A root signature alone cannot establish continuity. Clients still trust the
  validator to enforce consensus and avoid equivocation.

- **Coins and handoffs.** A coin is the spec's: a prepare proof, the coin's
  leaf and its path and index in the pending tree the proof states, and for a
  prepared sigil its publication. The prepare proof's statement holds the
  preimage of its digest beside it. For a prepared sigil it carries the
  pair, its nullifier digest, core, sigil anchor, excluded point, form and
  pending tree `(R, N)`. The other form carries the finalisation. Recipients can
  compare `R`, `N` and the time to recognise coins paid in the same
  finalisation and learn the batch's size. A filler's tag is derived like a
  payment's, so a path does not show which sibling slots hold fillers. The pending tree is emptied at every finalisation, so
  nothing in it links two finalisations of one account. A pending coin's
  receipt is a promise checked under a pinned key. Publication evidence comes
  from the ledger. The demo's published L1 publisher key material lets
  anyone sign an L1 receipt under that example identity.

## Tips to X handles: known limits

- **The registrar is trusted at first use.** A names service supplies both a registered handle's payment request and the name key that verifies it, so it could divert a sender's first direct tip to a handle; later tips are checked against the key the sender pinned then ([names and tips](wallet.md#names-and-tips)).
- **Diverged copies of one keyfile.** Two copies that each moved on conflict at backup; and pinned keys are a local cache that has no part in which backup wins, so a stale or diverged copy can replace a backup that held a pin, and a wallet restored from it accepts the handle's current key without the changed-key warning.
- **Claim status in a second tab can lag.** A tab whose claim answer was lost may show a tip "Arriving" (or "Not claimed") after the balance already holds it, when another tab collected and acknowledged the payout before this tab listed it.
- **Past payments show the handle's current picture and name.** Activity's tip rows and the Tip on X suggestions show the profile saved for the handle, which a later tip to a handle that changed owner replaces.
- **A suspension the registry could not save is lost at a restart.** The running service refuses (`503 storage`) a handle whose new owner's sign-in it could not save, but after a restart it is back to what it last saved, as if that sign-in had not happened, and serves the former owner until the new owner signs in again.
- **Saying yes to the faucet's tips offer links the account to the wallet's key.** It tells the tip service which name key belongs to the X account that just signed in at the faucet, which the faucet's blind tokens otherwise hide, and the registration follows that sign-in from the same browser ([faucet](wallet.md#faucet)).
- **Two handles of one wallet still correlate by timing and network.** They share no key, but one browser signs in, registers, tops up and lists both on one timer from one address, and their bundles name the same courier when it is the wallet's own ([several handles](wallet.md#names-and-tips)).
- **A wallet whose backup is too large never acknowledges its tip payouts.** A wallet with a backup courier tells the names service a payout is credited, which drops the payout and its claim's hint, only once a backup holding the credit is uploaded. A backup the courier refuses as too large (`Error::BackupTooLarge`) never holds it, so the service is never told: the payout stays listed with its hint, and a restore from the words (from the last backup the courier took) collects it again. The courier's limit is a constant (1 MiB, `MAX_BACKUP_BYTES`) and the history in a backup is never pruned, so such a backup does not fit again unless the courier's limit is raised; until then every payout the wallet collects stays at the service for good: its record, its escrow account's keyfile (which the service's poll reopens every 15 s) and its hint, listed to the wallet's key on every listing. Each counts against `max_escrows` (10,000 by default, every handle together), not against `max_escrows_per_handle` (which counts only tips not claimed yet), and no bound counts per key. The wallet's user sees nothing beyond the too-large backup itself ("Not backed up", the CLI's warning, and the CLI's note that the service was not told): its payouts are credited, and the web app keeps listing and collecting that handle every 20 s, uploading nothing again until the wallet changes. Enough such payouts fill `max_escrows`, after which the service refuses every new escrow for every handle (`429 full`; their senders keep those tips and take them back at expiry) until its operator raises the bound. A take-back or expiry refund of such a wallet's own tip is submitted from the keyfile alone, as any payment of it is: the refund is in no backup, and the keyfile is its only record. A wallet with no backup courier tells the service once the keyfile is saved.
- **An account linked after the backup is not recovered until its handle is named.** A restored wallet recovers the prior payments of every X account its backup records, whoever holds the handle now; an account it linked after that backup was saved is found only from a handle entered at the restore that still names it, or once it is linked again. Which handles the wallet linked is browser metadata a restore elsewhere does not bring: they are linked again only from a handle entered at the restore or a new sign-in.
- **What reaches a names service configured since is only what the wallet would tell it anyway.** Whatever a wallet keeps to send the names service later is bound to the origin of the service it was made for, and sent to no other: an escrow's spending key and coin proof (`Escrow::names`), a top-up's pending batch of signed bundles (`PendingUpload::names`), a browser's X sign-in code and a saved tip list. A faucet's opt-in code is offered only when the faucet that issued it (as its return labels it) is the names service configured. Everything else a wallet uses with the names service it uses with whichever is configured now, as a fresh wallet would: a sender's kept bundles for handles it tipped are checked by asking the new service who the handle names (`/key`, the handle only), so it learns which handles this wallet tips; a linked handle's entry (`glass_x_handle`, `glass_x_owed`) goes on signing top-ups, listings and claims there under the account's name key, which shows the new service the wallet's link to the account and hands it fresh bundles (addresses no other service was given); profile lookups and a restore's typed handles name handles to it. Signed calls name the network and are useless on another, but a service of the same network takes them. Nothing of this is a secret, and the newly configured service is the deployment's own; a wallet that should not show it these keeps the earlier names URL.
- The other limits of uploads, hints, restores and recovery are listed in [wallet.md](wallet.md#names-and-tips) ("What this does not cover").

## Deliberate differences and unresolved work

| Topic | Current implementation | Spec / next decision |
| --- | --- | --- |
| Mailbox keys and courier messages | Implemented in the wallet, node and core: an address is the blinded ID `H_bid(id, r)` and its courier mailbox is `H_addr(Q, H_bid(id, r))`, and requests carry the mailbox opening, a nonce and a signature covering the full deployment ID; mailbox list, read and delete are signed, one batch request lists many mailboxes, and list responses are sealed; every courier message is an HPKE envelope, base mode for introductions (each carrying HPKE-authenticated attribution under its card's key, so a request in it, sent when asking a contact that has not accepted, is provably from the card's holder) recoverable handoffs, and an opt-in carded handoff (a payer's card for a non-contact payee, attributed under the card's key), optional HPKE-authenticated handoff attribution, and authenticated control messages scoped to one contact; the wallet has a public card (rotatable), introductions with accept and dismiss, per-contact cards, contact updates (strictly later times, applied once, durable rotation retries and courier changes while awaiting peer confirmation, earlier cards kept for verifying attribution, courier-only changes keeping the card, a fresh card only on request, a fresh update to every contact after a restore, due per contact, and to one that accepts an introduction; requests, cancellations, declines and updates open under the contact's current card, with exact applied rotation replays under the previous key accepted solely for re-acknowledgement), signed requests between contacts with cancellation, decline and persisted outcomes (sent and listed requests kept as open, paid, declined, cancelled or dismissed), and persisted tombstones (cancellations kept per contact) that also delete the entry from the courier, and a handoff that tells a contact who paid when the user opts in; the keyfile and backup record the issued count and which addresses are the public and contact cards, and a restore collects two addresses beyond the count at courier routes known to the backup and can receive attributed handoffs there without the original contact assignment; a card may name no courier (pay directly only, no messages); each contact's mailboxes are also collected at the courier its last card named, and an unopenable entry on a contact's mailbox is retried by later pulls | Remaining gaps: the backup records no deposit addresses, because the wallet issues none, so a wallet that gains deposit addresses must exclude them from collection; a pending coin credited later and a stored history row do not name an authenticated payer (only a coin credited at once does, `Received::from`); a wallet collects at its own courier (not required), the one set for its contacts, the one a contact's cards name and its session's collection couriers, which name nothing in a card, and a card left at a courier the wallet has since left is no longer collected there. A card-rotation acknowledgement can end collection at the old courier before the peer reads a later courier-only update. A contact can be removed (its addresses stay collected, and nothing is sent), but a card cannot be edited by hand; the wallet sends a fresh update only after a restore, a courier change or the user's request |

The specification already specifies the 4-ary trees and their depths, the
indexed received set of coin IDs, the pending and finalisations trees with no
finalised watermark in the state, the moving anchor, coin time established by
the coin's check, the ID-bound genesis nullifier digest, ephemeral keys
derived from the seed (BIP32 children of a master bound to `(seed, genesis
root)`, by rotation index), the history's genesis leaf, and archive
publication serving. These are not open divergences.

Archive storage still involves a deliberate tradeoff: it keeps 184-byte sigil
records (nullifier, commitment, anchor root and count, publisher, tag, list head)
plus block metadata so it can reconstruct publication proofs. A nullifier
query finds its first occurrence. An exact pair query identifies a specific
competitor under that nullifier. A 64-byte `(nullifier, leaf_hash)` log
would require requests to supply the missing preimage.
