# HTTP API

One service per config section, each on its own `addr` (defaults: publisher
`:8080`, vRPC `:8090`, archive `:8100`, courier `:8110`, validator `:8120`,
explorer `:8130`, bridge `:8150`, and `glass faucet`'s own process `:8140`).
A service closes a connection that takes over 30 s to send the head of a request
(an idle keep-alive connection included), and answers `503` to a request that
takes over 60 s: the services share the node's file descriptors, so connections
that send nothing must not be able to hold them all.
`/status` is JSON; proof endpoints return bincode `*Response` types
(`crates/core/src/vrpc/mod.rs`, `crates/core/src/archive/mod.rs`) that name the
root they verify under. The vRPC and archive hold no key and sign nothing: a
response is a hash-only proof, and the client has the root it names signed by
the [validator](#validator) it pins. Each response that names a root is wrapped
in an `AttestedResponse { response, consensus, attestation }` (`crates/core/src/validator.rs`):
`consensus` is the `Consensus` the serving node's ledger runs, which a client
compares with its own before anything else and refuses on a mismatch;
`attestation` is the validator's `SignedRoot` over that root when the serving
node has it — its own signature if it runs the validator, else one fetched
from `[validator] url` and cached — and `None` otherwise. A node relays a
fetched signature only from a validator whose `RootAttestation` names the
node's own consensus and DA marker; across a mismatch its proofs go out with
`None`. A client uses `attestation` only if it is the pinned key's over exactly
the response's root, and asks the validator itself if not. A consistency proof names no root; it is served bare
and checked between two roots the client already holds. `{nullifier}`, `{anchor}`,
`{from}`, `{to}` and `{root}` are 64-char hex: a nullifier, or a history-MMR
root the service looks up in its own history.

The publisher, vRPC and archive report their node's consensus in `/status` as
`consensus_version`, `max_anchor_age` (`A`), `uniqueness_window` (`B`) and
`sequencing` (`"l1"` or `"validator"`), with `marker`, the DA txid marker the node scans for (hex, as configured;
empty when unset), and `scan_start_height`, the inclusive historical replay
origin or `null` when fresh ledgers start at the live tip. An explicit `0`
replays from DA genesis. Existing ledgers always resume their saved cursor.
This layer reports consensus version 11: origin-bound replay from version 9,
prepared sigils from version 10, and withdrawal commitments, claims and bridge
acknowledgements. Versions 7 and 8 already identified
earlier prepared-payment and withdrawal networks and are refused, as is version 6
replay history that may contain publications before its configured scan origin.
The sidecar remains format 21; older data directories must be re-synced.
See [Consensus version](docs/consensus.md#consensus-version).

## Publisher

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, pending, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height }`: the queue length, the consensus, the DA marker and the configured replay origin (`null` when unset). A wallet compares the consensus with its own before its first submission and refuses a mismatch. |
| `POST /tx` | Submit a wire-encoded `Transaction`; `200` once the sigil is accepted, which makes it certain to be ingested, with the 64-byte BIP340 receipt promising so, signed by the publisher key under L1 sequencing and by the validator key under validator sequencing (octet-stream; `receipt_message` in `claim::sigil`) — the same sigil again is accepted again, with the same receipt. Accepted means durable only when the node has a `data_dir` (`[archive]`, `[vrpc]` or `[publisher]`); without one the queue and publication log live in memory and a restart forgets them. Refusals start with a code word: `400` malformed/bad proof or signature; `409 in-ledger` nullifier spent for the next block; `409 conflict` a different sigil under the nullifier is queued or in flight; `422 stale` anchor older than the ledger's last `A` roots, so no block would accept it; `429 backlogged` too many bundles ahead for the anchor to stay admissible, or the queue holds `[publisher] max_queue` sigils already (default 10 000) — resend later. `507 persistence-required` an ephemeral validator publisher has exhausted its 8 MiB encoded signed-history budget; this is permanent for that process, so do not retry automatically. The browser remembers the pause across tabs and reopen and offers an explicit retry of the saved pending transaction. Configure a data directory for continued operation; already accepted work and duplicate receipts remain available. A restart of an ephemeral node loses its signed state. `503 behind` anchor is a root this publisher has not seen yet (it may be behind the vRPC that signed it) — resend later. |

## vRPC

Non-inclusion and inclusion proofs within retention `B'`; same routes for pruned and full shapes.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, tip_height }` |
| `GET /non-inclusion/{nullifier}` | Unspent *now* (window SMT), under the vRPC's tip root — used by `receive` to obtain the root the validator is asked to attest and the sender's anchor is checked against; `publish` gets the same statement as the last tile of its lifetime range. Wallet `init` creates an account offline. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Tiled lifetime-uniqueness range from the account anchor root `{anchor}` to the tip — fetched by `publish` with the wallet's own anchor; the response opens the anchor's newest block under that root and ends at the newest leaf of the root it names. `404` if the anchor is not in the vRPC's history or an older hop is out of reach (use archive). |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | The same, ending at the root `{end}` and verifying under it — what a prover fetches after its sigil landed, to reach a root within `B` of the landing block; the response's root is `{end}`. |
| `GET /inclusion/{nullifier}` | Inclusion of the `(sigil, publisher)` tuple within the retained blocks — what `ratchet` takes up: the publication proof of the wallet's own sigil, served under the root the ledger had right after the sigil's block (the account's anchor); `404` past `B'` (use archive). Same response type and verification as the archive's. |
| `GET /consistency-roots/{from}/{to}` | History-MMR append-only proof between two roots — anchors a newer root to a trusted one; `404` if either root is not in the vRPC's history. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications (after a DA reorganisation, the block that carries the bundle now) — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: a DA block whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed. Under validator sequencing, the carried block's ordinal, publisher, ordered sigils, root and signatures must match the node's accepted history, and an exact replay may relocate this evidence. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

## Archive

Full history, any gap. Standalone `Archive` or co-located `FullVrpc`.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, tip_height }` |
| `GET /inclusion/{nullifier}` | Full-history inclusion of the *sigil* (ever accepted — finality). Two levels: a path from the leaf `H(nullifier ‖ cm(σ) ‖ sig ‖ publisher)` to its block's sigil-tree root, then the block's history leaf at its ordinal. Carries the account-state commitment, signature, and publisher the leaf is recomputed from, so it attests which transition landed, who published it, and in which block. The response's root is the one the ledger had right after that block, of which the block is the newest leaf — the root an account ratcheting on the sigil anchors at — however far the tip has moved since. The vRPC serves the same response within its retained blocks; the archive serves it over any gap. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Range non-inclusion from the anchor root, any gap. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | Range non-inclusion from the anchor root ending at `{end}`, any gap. |
| `GET /consistency-roots/{from}/{to}` | History-MMR consistency between two roots, any gap. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications (after a DA reorganisation, the block that carries the bundle now) — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: a DA block whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed. Under validator sequencing, the carried block's ordinal, publisher, ordered sigils, root and signatures must match the node's accepted history, and an exact replay may relocate this evidence. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

## Validator

Root attestation, and the only service that holds the root-signing key. It
reads the ledger of the node it runs in.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ validator }`: the x-only public key clients pin. |
| `GET /root/{root}` | `RootAttestation { signed, consensus, marker }`: the `SignedRoot` over exactly `{root}`, if this node's ledger has had it: its tip or any earlier root, with the ledger's `Consensus` and DA marker. `404` otherwise: the validator is behind the node that served the proof, or that node's root is not the ledger's. A signature states that the root was in the validator's history, not that it is the tip. A wallet refuses an attestation made under another consensus (it ignores `marker`); a node relaying signatures from `[validator] url` relays none made under another consensus or marker than its own. |

## Explorer

What the web app's block explorer (`/explorer`) shows, on default port
`:8130`, all of it public: sigils by nullifier, the DA blocks and transactions
that carried them, and the sigils the co-located publisher accepted that no
scanned block holds yet. A sigil is an ephemeral key, a hiding commitment, an
anchor and a signature, so nothing here names an amount, an address or an
account. It serves the publication index of a ledger the node keeps, so it
runs beside `[publisher]`, `[vrpc]` or `[archive]` (`[explorer] enable`,
`addr`); the publisher's queue only when the node runs the publisher.

Under [validator sequencing](docs/consensus.md#sequencing-modes), on the node
that runs the validator, the blocks are the ledger's own, read from the
validator's record (the publication log) rather than from the DA layer: each
exists, signed, before any DA block carries it, and `/blocks` says where each
stands on its way there. A node that only scans batches lists the blocks it
has scanned back, as under L1 sequencing.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ marker, scanned_height, shielded_blocks, publisher, sequencing }`: the DA txid marker publications carry, the last DA height scanned (`null` on the memory DA), how many blocks `/blocks` lists in all, whether `/pending` has a publisher behind it, and the sequencing mode (`"l1"` or `"validator"`). |
| `GET /blocks?before={number}&limit={n}` | The blocks, newest first, numbered below `before` when given, at most `limit` (default 20, at most 100). Under L1 sequencing the shape is `[{ number, height, block_hash, root, complete, txs: [{ txid, nullifiers }] }]`: DA blocks that carried accepted publications, with `complete` true only when the listed carriers include the complete canonical block, `number` the block's place among all the blocks listed, 1 the oldest. A bundle a later block carried again (a reorganisation re-landing it, or a copy) is listed only there. A DA block is listed once per ledger root its bundles were accepted under (a block that re-landed bundles after a reorganisation has more than one), so pages go by `number`, not `height`. Under validator sequencing `complete` is absent: these are the ledger's blocks, `number` the block's ordinal, each with `nullifiers` (its sigils', there before any transaction carries them) and `state`: `"sequenced"` (signed, in no batch yet: `height` and `block_hash` are `null`, `txs` empty), `"posted"` (its batch was sent and no scanned block holds it: `txs` names the transactions sent, `height` is `null`) or `"l1_confirmed"` (its batch landed in the DA block `height`, with `confirmations`, how many DA blocks the node has scanned since, 1 for the block itself). Until the batch lands the validator is the only source of a block, so `sequenced` and `posted` rest on its word alone. |
| `GET /block/{ordinal}` | Under validator sequencing, one ledger block as the validator signed it, whether or not a batch carries it yet: `{ kind: "block", state, ordinal, publisher, count, sigils: [{ nullifier, commitment, anchor, signature }], root, signature, txids, bytes }`, hex throughout, `bytes` the block's encoded length inside a batch, `txids` the transactions carrying its batch, if any. `404` for an ordinal the validator has not sequenced, or under L1 sequencing. |
| `GET /pending` | `{ queued, queued_count, in_flight }`: the first 100 nullifiers the publisher accepted, each with a receipt, and has not bundled yet, and how many it holds in all (`queued_count`, at most `[publisher] max_queue`); and the bundle it sent that no scanned block holds yet, `{ txids, nullifiers }` (`txids` empty until broadcast), or `null`. Under validator sequencing `in_flight` is always `null`: a batch in flight carries blocks `/blocks` lists as `posted`, and `queued` holds what is not sequenced yet. Validator mode reads at most 100 queue entries and the queue count, without loading historical batch bodies, including orphaned batches after a rebuild. |
| `GET /bundle/{txid}` | The publication a DA transaction carried, decoded. A bundle: `{ kind: "bundle", carrier, framing, publisher, signature, groups: [{ anchor, count, sigils: [{ nullifier, commitment, anchor, signature }] }], bytes }`; a batch: `{ kind: "batch", carrier, framing, tag, count, blocks: [{ ordinal, publisher, count, sigils, root, signature }], bytes }` (`tag` the batch's own first byte, `c2`). Hex throughout. `carrier` is `"annex"` or `"witness"` and `framing` the parts around the bundle in transaction order, each `{ kind, … }`: for an annex `annex_prefix` and `annex_tag` (`hex`); for a commit-reveal reveal `signature`, `key`, `op` (`name`: `OP_CHECKSIG`, `OP_FALSE`, `OP_IF`), `envelope_tag`, one `data` per push (`bytes`; the payload's bytes are not repeated), `op` `OP_ENDIF`, `control_block`. `bytes` is the annex's length, or the leaf script's. On the Mutinynet DA the node fetches the transaction and reads it as its scanner does, so carrier and bytes are what was mined, whoever published it and whatever `da_publish` is; `404` for a transaction without our txid marker or publication, `502` if the DA backend cannot be read. On the memory DA, which has no transactions, it is the co-located publisher's log shown as an annex (`404` without a publisher). |
| `GET /publication/{nullifier}`, `GET /publications/{root}` | As on the [vRPC](#vrpc). Under validator sequencing a sigil is indexed once the batch carrying its block is scanned, under the root its block made. Authenticated history-leaf openings preserve indexing beyond sigil retention, including catch-up batches larger than retention. |

Explorer pagination under validator sequencing has both a count limit and a
360,000-byte encoded body budget (at least one block is allowed). A short
nonempty page is not an end-of-history signal; continue with `before` equal
to its final block number. `/status.sequencing` reflects the configured mode
also on scan-only nodes. Publication lookup `number` is a DA landing counter,
not an L2 ordinal. Scan-only validator `/blocks` responses carry stable canonical
ordinals and the same byte-budgeted L2 listing shape as the sequencer.

Raw `/bundle/{txid}` bundle and batch responses include `verification: "not_checked"`.
This route decodes DA bytes, including malformed-signature data, and never
attests validator acceptance. Neither this route nor `/block/{ordinal}`
authenticates the bytes to the browser: the explorer has no local publication
verifier. It labels all returned block, bundle, and batch bytes as unverified
claims, including commitments and signatures beside a matching local wallet
key, even if the server reports `verification: "verified"`. Matching the key
does not establish that this wallet signed the payload or owns its claimed state.
The decoder bounds block-count allocation by the supplied payload length.

## Bridge

The party that would hold the deposited BTC and pays withdrawals
([spec](docs/spec.md#withdrawal-flow)), on default port `:8150`
(`[bridge] enable`, `addr`; needs `[vrpc]`, whose ledger view it checks claims
against). This demo has no deposits and no BTC behind the ledger's value, so by
default the bridge **records** each payout it would make and broadcasts no L1
transaction; the checks, the paid set and the confirmation depth are the real
thing. With `[bridge] payout_secret` on a Bitcoin DA it also **broadcasts** each
payout from that key's own balance (see [payout transactions](#payout-transactions)).
See [withdrawals](docs/wallet.md#withdrawals) for the wallet's side.

A claim is a `WithdrawalClaim` (bincode, the hex form decoded): the coin's
`CoinHandoff`, as the sender would hand a payee, plus the opening of its
`recipient` field — the raw `scriptPubKey` and a 32-byte salt. The bridge
verifies the handoff as a payee would, that the opening commits to the coin's
recipient, that the script's type and the value pass its policy, and that a
pending coin's receipt is the network's receipt key's; a completed proof's
anchor must be a root the node's own ledger has had. It answers with its
**acknowledgement**, a BIP340 signature over `H(0x10 ‖ bridge ‖ key)`, where
`key` is the coin's **withdrawal key**, `H(0x0f ‖ identifier ‖ recipient ‖
amount_le)`: a hash of the whole leaf, so one coin is paid once however it is
proved, and no other coin can take its place. A settlement pass every few
seconds completes each pending claim's proof from the node's own publication
proof once the sigil is in its ledger, and once the DA block carrying the
sigil's block has `[bridge] depth` confirmations (read from the publication
index, so under validator sequencing once the batch landed) records the key as
paid and the payout. Every record is appended to `withdrawals.jsonl` under
`[bridge] data_dir` and synced before it takes effect. Startup truncates only
an unterminated final record; corrupt complete records still fail startup.

| Route | Returns |
|---|---|
| `GET /health` | `200 OK`; `503` after a claim-log write failure, with restart required. |
| `GET /status` | `{ bridge, receipt_key, depth, scripts, min_value, claims, paid, payouts, address? }`: the bridge's x-only key (hex), the receipt key it checks pending coins against, the depth `D`, the script types it pays (`p2wpkh`, `p2wsh`, `p2tr`, `p2pkh`, `p2sh`), its minimum in satoshis, and how many claims it holds and has paid. `payouts` is `"recorded"`, or `"broadcast"` with the `address` payouts are made from. |
| `POST /claims` | Octet-stream body: the claim. `201` acknowledged or `200` already held (including paid claims, returning the stored acknowledgement and payout without another write or payout), JSON `{ key, acknowledgement, new, state, payout? }` (`state` one of `acknowledged`, `paid`, `expired`, `rejected`; hex throughout). `400` not a claim; `422` refused, with the reason as text: the handoff does not verify, the opening is not of the coin's recipient, the script or value fails the policy and the bridge holds no claim for the coin (a key it already holds was admitted under an earlier policy and is not refused under a later one), the receipt is not the network's, the proof's anchor is unknown here, or the attempt cannot replace the held claim. `500` the claim could not be durably logged. |
| `GET /claims/{key}` | `{ key, script, value, acknowledgement, received_at, state, payout?, reason?, txid?, fee?, transaction_fee?, paid? }`; `404` unknown. A `paid` claim's `payout` is `{ key, script, value, anchor, height, confirmations, recorded_at }`: what the L1 transaction carries, the DA block it was recorded against and its confirmations then. Once a broadcasting bridge has signed the payout transaction, `txid` names it, `fee` is the fee deducted from the withdrawal, `transaction_fee` the total mining fee, and `paid` what the script receives, in satoshis. |
| `GET /payouts` | Every payout recorded, oldest first; each with `txid`, `fee`, `transaction_fee` and `paid` once its transaction is signed. |

### Payout transactions

Broadcast mode requires `[bridge] data_dir` so paid keys and signed transactions
survive restarts. This is checked before backend startup and catch-up.
The bridge holds an exclusive lock on `withdrawals.lock` in that directory
before reading or repairing `withdrawals.jsonl`. A second opener fails at once;
the lock is released when the store closes, including on startup errors. The
lock file remains on disk and must not be removed while a bridge is running.
The bridge payout key must derive a different P2TR funding script from the DA
key. Opposite secret scalars are rejected too: they derive the same address.

A bridge with `[bridge] payout_secret` pays from that key's P2TR key-path
address, which stands in for the spec's bridge script: it is a single hot key,
and its balance is whatever was sent to it, unrelated to the ledger's unbacked
value. After each settlement pass it makes one transaction per paid claim:

| Output | Script | Value |
|---|---|---|
| 0 | the withdrawal's script | the coin's value less the size fee (1 sat/vB) |
| 1 | `OP_RETURN` and the 32-byte withdrawal key | 0 |
| 2 | the bridge's address | the change, omitted when it would be dust and left to the fee |

The withdrawal pays only the size fee: `paid + fee == value`. Any omitted dust
change is paid by the bridge in addition, so `transaction_fee` includes both
the withdrawal fee and the bridge's discarded change. The signed log retains
the total mining fee; the API derives the withdrawal fee from its value and
the signed output, including for existing logs. A payout consumes the coin's
value plus any discarded bridge change. It
spends confirmed outputs and the unconfirmed change of its own payouts. The
signed transaction is appended to `withdrawals.jsonl` (a `signed` event) before
its first broadcast. Each pass checks logged payouts in signing order, so a
parent is rebroadcast before a payout that spends its change. Esplora's address
mempool and UTXO list are each fetched once per pass. The mempool page is only
a positive presence hint: a transaction omitted by its 50-entry limit is
looked up directly before any rebroadcast. The local input pool is
updated after each signed transaction, adding change only after ingestion.
Failed retries
are reported when their error changes and skipped; a successful retry resets
that warning suppression. Their inputs remain reserved, while independent
payouts can proceed. A payout is never rebuilt, so a withdrawal has at most one
transaction across failures and restarts.

Payouts are rechecked until six confirmations. Once that depth is observed,
the process stops checking that transaction; restarting clears this cache and
checks every logged payout again. A deeper reorg may require operator recovery.
A claim the address cannot fund is skipped so smaller claims can proceed; its
shortfall is reported once per process until the claim is paid, and it is
retried every pass.
A log write failure stops new payouts. First broadcast/ingestion failures are isolated just like retries; their
inputs remain reserved and independent claims can proceed in the same pass.
A claim whose value cannot cover
the fee and the script's dust limit stays recorded without a transaction; its
warning is emitted at most once per process. Claims below the one-input/no-change
minimum are skipped without chain queries
for the rest of the process. Oversized payouts are rejected before signing or
logging, using Bitcoin standard relay policy's 400,000 WU limit. They and other
fee-limited claims are rebuilt only when
the available input layout changes. A block alone does not trigger a rebuild. Dust-cache entries are removed when
a transaction is signed or the claim is no longer unresolved. Payouts are not
rolled back: a reorganisation that removes a paid sigil's block leaves the
transaction standing, and one that conflicts a logged payout's inputs needs an
operator. On an RPC backend the bridge keeps its own watch-only wallet,
`glass-coins-bridge`, for the address.

A pending claim with no retained inclusion after its anchor becomes stale is
`expired`; on a pruned node this does not establish that the sigil never landed.
Any unpaid pending claim can be replaced with a verified later pending handoff
or a completed proof. A completed proof can be replaced only when its anchor
lacks complete publication evidence and the replacement proof's anchor has it;
different proof bytes alone do not append another claim record. This also
covers superseded sigils and completed claims waiting for absent or rewound
publication evidence. Paid claims are final.
The default depth of 1 gives no reorg margin. `/status` is unsigned, including
its policy; the pinned bridge key authenticates acknowledgements only.
The bridge's acknowledgement is a record of what was claimed, which
the sender keeps; it promises payment only on finalisation. A withdrawal has no
refund path, so a bridge that never pays strands the coin: the trust deposits
would place in the bridge's custody, extended to its liveness, and in this
demo the bridge's entire operation.

## Courier

Opaque, persistent mailboxes on default port `:8110`. Addresses and entry ids
are 64-character hex digests; an entry's id is the hash of its raw body.

| Route | Returns |
|---|---|
| `GET /health` | `200`, `OK` |
| `POST /{address}` | Octet-stream body; `201` new or `200` already held, JSON `{ id, new }`. `400` bad address or empty body; `413` body over `MAX_PROOF_BYTES`; `507` mailbox or store full; `500` I/O error. |
| `GET /{address}` | `200`, JSON `{ entries: [{ id, size, posted_at }] }`, oldest first; an unknown mailbox is empty. `400` bad address; `500` I/O error. |
| `GET /{address}/{id}` | `200` octet-stream bytes or `404` absent/expired. `400` bad address or id; `500` I/O error. |
| `PUT /backup/{key}` | Octet-stream body: the 32-byte hash of the backup it replaces (all zero for the first), a 64-byte BIP340 signature by `key`, then the backup. `204` stored; `400` bad key or short body; `403` bad signature; `409` the courier holds another backup than the one named; `413` backup over `MAX_BACKUP_BYTES`; `507` backup cap reached; `500` I/O error. |
| `GET /backup/{key}` | `200` octet-stream backup or `404` none or expired. `400` bad key; `500` I/O error. |

`MAX_PROOF_BYTES` is 512 KiB. Defaults are 64 entries per mailbox, 1 GiB
store-wide, and a 7-day TTL, configurable through `[courier] mailbox_cap`,
`store_cap_mb` (MiB), and `ttl_hours`; each entry counts at least 4 KiB against
the store cap. Full mailboxes/stores refuse new entries without evicting
existing ones. Expiry is checked on mailbox access and by an hourly sweep;
`[courier] data_dir` is required.

An address is the read capability for its mailbox: anyone holding it can list
and fetch every handoff posted to it, and coin proofs and pending coins are
stored in plaintext.
Hand each payer its own address (`wallet address --new`). A gift (see [gifts](docs/wallet.md#gifts)) is a payment to the address of a throwaway account whose secret is in a link: the courier holds that mailbox like any other, and whoever has the link reads it. The store's
directories are created `0700` and its files `0600`, so other accounts on the
host cannot list or read mailboxes. Posting is open and
unpriced, so anyone can fill the store, after which deliveries are refused
(`507`) until entries expire. A wallet pulling lists every address it has
issued from one client, so the courier can link them.

It also keeps one account backup per key, for a wallet's encrypted backup
([wallet](docs/wallet.md#backup-and-restore)). `{key}` is a 64-character hex
x-only public key. An upload is signed over
`H(0x0a ‖ key ‖ previous ‖ H(backup))` (`glass_core::backup`), and replaces
the backup held only when `previous` is the hash (`hash_bytes`) of that
backup, so a signed upload cannot be replayed once another has replaced it,
and of two writers only the one that read the latest wins. Replacement is
atomic (temporary file, sync, rename). `MAX_BACKUP_BYTES` is 1 MiB. Backups
count against a cap of their own, apart from the mailboxes', so they cannot
crowd deliveries out: 256 MiB by default (`[courier] backup_cap_mb`), each
backup at least 4 KiB. A backup expires a year after its last upload
(`backup_ttl_days`, default 365), checked on access and by the hourly sweep;
an upload over the backup held, even of the same backup, keeps it another
year, and once expired it is as though none was held. The courier sees only
the key and the ciphertext; anyone can read a backup.

A payment reaches the mailbox as a `CoinHandoff` (tagged bincode): a
**pending coin** — the payer's prepared sigil, the coin's opening in the sent
coins it commits to, and the publisher's receipt — posted as soon as the
publisher has accepted the sigil, or the whole **coin proof**, posted once the
payer has ratcheted on the sigil. A wallet also posts a
[payment request](docs/protocol.md#payment-requests), as its bech32m text, to a
contact's mailbox, asking that contact to pay it. The wallet reads an entry as
a handoff first, then as a payment request; it keeps a pending coin only if
its prepared sigil and opening verify and its receipt verifies under the
network's receipt key, and the pinned validator attests its exclusion endpoint.
The wallet retains separate replacement candidates within local count and byte
limits. A landed handoff can be verified and credited directly even when the
queue is full; an unknown endpoint or unlanded overflow is deferred without
marking the mailbox entry seen. A wallet awaiting its own ratchet also defers
credit transitions without stopping the pull or marking those entries seen;
requests and retainable pending candidates can still be processed. A receipt
that fails the pinned key is rejected with a receipt-specific diagnostic.
Once its account can transition, it credits a pending coin whose sigil has
landed, or a whole proof. Requests are plaintext and anyone holding the address can post
one, so a mailbox can be filled with requests nobody asked for.

The courier may lose or withhold handoffs; receivers verify every one themselves,
with the same caveat as the rest of this demo: the client-side PCD proof system
is still stubbed and does not yet enforce account validity cryptographically.

## Faucet

`glass faucet` (`[faucet]`, default port `:8140`), a separate process from
`glass node`: a wallet of its own that pays a fixed amount (`[faucet] amount`,
default ₿ 100) to each social login at most once a day (UTC), and, with
`[faucet] welcome_addr`, each new web wallet the app's server asks it to
welcome. A login signs in once every thirty days for that period's claim
tokens (RFC 9578 privately verifiable tokens, type `0x0001`), one a day, and a
claim redeems the day's token with no sign-in. See
[the faucet](docs/wallet.md#faucet) for its trust model. Token requests,
responses and tokens are the RFC's `TokenRequest` (52 bytes), `TokenResponse`
(145 bytes) and `Token` (146 bytes) structures in hex, concatenated where
there are several.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ amount, balance, providers, issuer, today, token_keys, private_google, welcome_amount, welcome_available }`: what a claim pays, what the faucet holds, the logins it offers (`github`, `google`, `x`), the name its tokens are issued under (`[faucet] url`), the day a claim made now spends a token of (days since the Unix epoch, UTC), the days a period may cover as of today, twenty-nine back to twenty-nine on, each with the public key its tokens are signed with (`[{ day, key }]`, a compressed P-384 point in hex, earliest first), the private Google sign-in (`{ client_id, auth_url, keys_url }`: the OAuth client, Google's authorization endpoint and where its signing keys are read; `null` when not offered), and the welcome amount (`null` without a welcome listener). `welcome_available` is true when the listener is enabled and a new welcome fits both the remaining unreserved balance and queue capacity; concurrent claims or welcomes can change it before a request arrives. This additive field does not change payment or persistence formats; older clients can ignore it, and retry clients hide the action if it is absent. |
| `GET /login/{provider}?tokens={requests}&first={day}` | Starts a login for the wallet's token requests: one `TokenRequest` for each of the thirty days from `first`, in order, in hex; `first` is today, or yesterday for a sign-in begun just before midnight UTC. `303` to the provider's authorization page (authorization-code flow with PKCE), setting the cookie `glass_faucet_state` to the login's `state` for ten minutes (`Secure` when `[faucet] url` is https). `403` when the browser's `Sec-Fetch-Site` is present and neither `same-origin` nor `same-site`: a login starts from the app on the faucet's site. Requests that are not thirty, or a `first` that is neither, go back to the app at once with `faucet=request`. `404` for a provider not configured. No payment request or address is sent. |
| `GET /callback/{provider}?code=&state=` | Where the provider sends the browser back. The `state` must be a login started here, not expired or used, and equal the cookie; the code is exchanged for a token, which reads the account's id from the provider's user info; the login's token requests are then put on record for the account, for the thirty days from `first`. Nothing is paid. Always `303` to `[faucet] app` with `faucet=` the outcome: `issued` with `provider=` the login's (the requests are on record, also when the same requests were already; `POST /tokens` answers them), `claimed` with `next=` the Unix time the account's running period ends, thirty days from its sign-in (it has another wallet's requests on record), `expired` (also a login dropped for newer ones beyond 10 000 under way), `denied` (the provider reported an error, e.g. the user declined), `request`, or `failed`. |
| `POST /tokens` | Body `{ "tokens": "<token requests>", "first": day }`: thirty to fifty-nine requests, one for each day from `first`. `200 { "start": day, "tokens": "<token responses>" }` when thirty of them in a row are a period on record that is not over: the day it started and one `TokenResponse` for each of its days, signed with that day's key. Repeatable, and needs no sign-in: a restored wallet, which does not know when its period started, sends a request for every day in `token_keys` and is answered with the period it has. `404 { "error": "unknown" }` otherwise. |
| `POST /private/google/nonce` | Body `{ "tokens": "<token requests>", "first": day }`, the wallet's requests for the slot `google` (the same as for the Google login) and the thirty days from `first`, as for `/login`. `200 { "nonce", "expiry" }`: the nonce a private Google sign-in for these requests must carry (43 base64url characters) and the Unix time it expires, ten minutes on. `400 { "error": "request" }` for requests that are not thirty or a `first` that is neither today nor yesterday; `404` when `[faucet.google_private]` is not configured. Keeps no state. |
| `POST /private/google/join` | Body `{ "tokens", "first", "expiry", "proof", "public_inputs" }`: the token requests, first day and expiry the nonce was issued for, the proof in base64 and its 145 public values as hex field elements (the RSA modulus in 18 limbs of 120 bits, least significant first; `aud` as 80 bytes then its length; `nonce` as 44 bytes then its length; the account's nullifier). Puts the requests on record for the proved account, as a login's callback does. `{ "outcome": o }` with status `200` `issued`, `409` `claimed` with `next` (the account has another wallet's requests on record), `400` `request` (malformed) or `expired` (not the nonce issued for these requests and expiry, or past it), `403` `client` (a token for another OAuth client), `key` (not signed by a key Google publishes) or `proof` (does not verify), `502` `failed` (Google's keys or the verifier out of reach, or the record not written). `404` when not configured. |
| `POST /redeem` | Body `{ "token": "<token>", "request": "<payment request>" }`: a claim. Pays `request` `[faucet] amount` if `token` is today's and unspent. `{ "outcome": o }` with status `200` `paid` (the sigil is accepted; the proof follows through the request's courier once it lands), `409` `spent` (redeemed already, or being redeemed), `400` `token` (not this faucet's token for today) or `request` (another network, a courier other than `[faucet] courier`, or an amount other than a claim's), `503` `empty` or `busy` (the last payout did not land within two minutes), `502` `failed`. Only `paid` spends the token. May take up to two minutes while an earlier payout lands. |

On `[faucet] welcome_addr` only, a loopback address apart from the public API
above, for the wallet app's server on the same host:

| Route | Returns |
|---|---|
| `POST /welcome` | Body `{ "request": "<payment request>" }`. `202 { "queued": n, "payment_status": s }` once the welcome is queued (`n` the queue's length), paid `[faucet] welcome_amount` (default ₿ 5) in a later batch, many payees on one sigil. Acceptance preconfirms the payout; the background delivery worker uploads its finalised proof after the sigil lands. The faucet defers uploads while preparing or settling payouts and releases its wallet lock for each courier call. Retries of a queued recipient address return `202` without another queue entry; retries of an address already in persisted sent history return `202 { "queued": 0 }` without another payment, including pending publication or failed delivery and previous claim payouts. A retry of a paid address also schedules re-delivery of proofs for its existing transfers, including already Delivered transfers whose courier entries may have expired; it never creates another coin. Proofs are built from the current account state and may differ from the first delivery, but each prepared proof is retained across failures within that recovery request. Re-delivery requests coalesce by address, with at most 1,000 pending addresses (`503 full` beyond that). A retry during active recovery does not restart it or resend completed transfers; later payouts to the same address use normal delivery. Successful transfers complete independently; preparation, upload or persistence failures remain queued only until twelve upload rounds or two minutes from the first HTTP upload, whichever comes first. A round counts only when at least one HTTP upload begins; proof preparation, wallet-lock waits, and skipped uploads spend no upload budget. Queued requests do not spend attempts or expire before their first turn. Each recovery schedules retries at least five seconds after its own preceding attempt finishes, independently of worker wake-ups for other addresses. Ready recoveries run before the normal backlog; recovery gets a bounded turn starting uploads for at most five seconds per pass, allowing in-flight uploads to finish. Normal delivery yields after five seconds only for a due recovery that is not in preparation-only backoff, and otherwise drains without a turn limit. This readiness decision is made once when the normal turn reaches five seconds and cached for the rest of that turn; a cheap generation check yields to newly admitted requests without rescanning the maps, after any in-flight upload finishes. Preparation-only failures have a separate limit of twelve failed rounds or two minutes from the first actual preparation error; reaching either limit removes the recovery. Wallet-lock waits or skipped turns with no error do not consume either budget. Only already Delivered transfers enter recovery; Pending, Confirmed and DeliveryFailed payouts remain eligible for ordinary delivery regardless of recovery requests. Expiry is checked before each transfer and immediately before its upload, including after waiting for the wallet lock. An upload already in flight may finish after expiry and have its result recorded, but no further uploads start for the expired request. A dedicated worker wakes immediately on a recovery request, releases the wallet lock during courier calls, and otherwise waits five seconds after each completed delivery pass before retrying, without catching up missed timer ticks. Recovery progress is in memory. Submit another `POST /welcome` for the same address if recovery ends without delivery or a restart interrupts it; this retries the existing transfers without another payment. A `202` acknowledges scheduling, not successful delivery. Its additive `payment_status` is the sender's admission state, decided under the queue lock: `new` for a newly queued payment; `pending` for an address already queued, or paid with a sent transfer not yet Delivered (its first delivery is under way); `redelivering` for a paid address whose transfers are all Delivered, now scheduled for proof re-delivery. None establishes receipt or credit by the recipient. The app server forwards it with `welcome: true`; older faucets omit it and the app shows a neutral acceptance notice. No signed or persisted format changes. Re-acknowledging an already Delivered transfer neither rewrites the keyfile nor emits another delivery event. Deduplication survives restart with the same faucet wallet; unpaid queues are in memory and must be requested again after restart. `400 { "error": "request" }` for a request the faucet cannot pay (as `/login`'s), `503 { "error": "empty" }` when the faucet holds less than this welcome and every one queued before it (a `202` reserves its coins), `503 { "error": "full" }` with 1,000 queued. |
