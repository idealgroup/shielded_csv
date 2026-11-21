# HTTP API

One service per config section, each on its own `addr` (defaults: publisher
`:8080`, vRPC `:8090`, archive `:8100`, courier `:8110`, validator `:8120`,
explorer `:8130`, bridge `:8150`, and `glass faucet`'s own process `:8140`,
which also serves the [names service](#names) under `/names`).
A service closes a connection that takes over 30 s to send the head of a request
(an idle keep-alive connection included), and answers `503` to a request that
takes over 60 s: the services share the node's file descriptors, so connections
that send nothing must not be able to hold them all. Both of the faucet's
listeners do the same, but for its `POST /redeem`, which may wait two minutes
for a payout to land and is answered `503` after three.

The vRPC's and the archive's inclusion, range and consistency proofs are made
off the request-serving threads. Range and consistency proofs are made at
most four at a time across the node: one from an old root is as long as the
history it spans, and the others wait their turn, so under a flood of them a
request that waits past the 60 s is one of the `503`s. Inclusion proofs take
no turn. Consistency hashing and range-snapshot work run with the ledger lock
released, allowing the publisher, scan and sequencing to progress between
reads ([consensus](docs/consensus.md)).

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
This layer reports consensus version 13: origin-bound replay from version 9,
prepared sigils from version 10, withdrawal commitments, claims and bridge
acknowledgements from version 11, typed on-chain/Lightning withdrawal openings
from version 12, and validator batches that carry each block as a signed bundle
from version 13. Versions 7 and 8 already identified
earlier prepared-payment and withdrawal networks and are refused, as is version 6
replay history that may contain publications before its configured scan origin.
The sidecar remains format 21; older data directories must be re-synced.
See [Consensus version](docs/consensus.md#consensus-version).

## Publisher

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, pending, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height }`: the queue length, the consensus, the DA marker and the configured replay origin (`null` when unset). A wallet compares the consensus with its own before it signs a sigil for this publisher and refuses a mismatch. |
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
| `GET /consistency-roots/{from}/{to}` | History-MMR append-only proof between two roots — anchors a newer root to a trusted one; `404` if either root is not in the vRPC's history. The proof carries 32 bytes for every block between the roots and its span is not bounded, since a wallet crosses a gap in one proof or not at all ([status](docs/status.md)). |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications: the latest carrier scanned, so after a DA reorganisation the block that carries the bundle now, and after a copy of the bundle in a later block, that copy. A display location only; confirmation depth is counted from `/publications/{root}` — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the earliest DA block, among those still on the chain the node scanned, whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed, the next complete one then taking over. Under validator sequencing, the carried block's ordinal, publisher, ordered sigils, root and signatures must match the node's accepted history. An exact copy of the carriers in a later DA block, which anyone can post, is a valid carrier but never replaces this location: it is what the bridge counts withdrawal depth from, so a copy cannot make a block look younger. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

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
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications: the latest carrier scanned, so after a DA reorganisation the block that carries the bundle now, and after a copy of the bundle in a later block, that copy. A display location only; confirmation depth is counted from `/publications/{root}` — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the earliest DA block, among those still on the chain the node scanned, whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed, the next complete one then taking over. Under validator sequencing, the carried block's ordinal, publisher, ordered sigils, root and signatures must match the node's accepted history. An exact copy of the carriers in a later DA block, which anyone can post, is a valid carrier but never replaces this location: it is what the bridge counts withdrawal depth from, so a copy cannot make a block look younger. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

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
| `GET /status` | `{ marker, scanned_height, shielded_blocks, publisher, sequencing }`: the DA txid marker publications carry, the last DA height scanned (`null` only until the node has scanned or seeded a block, as on a memory DA that has none yet), how many blocks `/blocks` lists in all, whether `/pending` has a publisher behind it, and the sequencing mode (`"l1"` or `"validator"`). |
| `GET /blocks?before={number}&limit={n}` | The blocks, newest first, numbered below `before` when given, at most `limit` (default 20, at most 100). Under L1 sequencing the shape is `[{ number, height, block_hash, root, complete, txs: [{ txid, nullifiers }] }]`: DA blocks that carried accepted publications, with `complete` true only when the listed carriers include the complete canonical block, `number` the block's place among all the blocks listed, 1 the oldest. A bundle a later block carried again (a reorganisation re-landing it, or a copy) is listed only there. A DA block is listed once per ledger root its bundles were accepted under (a block that re-landed bundles after a reorganisation has more than one), so pages go by `number`, not `height`. Under validator sequencing `complete` is absent: these are the ledger's blocks, `number` the block's ordinal, each with `nullifiers` (its sigils', there before any transaction carries them) and `state`: `"sequenced"` (signed, in no batch yet: `height` and `block_hash` are `null`, `txs` empty), `"posted"` (its batch was sent and no scanned block holds it: `txs` names the transactions sent, `height` is `null`) or `"l1_confirmed"` (its batch landed in the DA block `height`, with `confirmations`, how many DA blocks the node has scanned since, 1 for the block itself). Until the batch lands the validator is the only source of a block, so `sequenced` and `posted` rest on its word alone. |
| `GET /block/{ordinal}` | Under validator sequencing, one ledger block as the validator signed it, whether or not a batch carries it yet: `{ kind: "block", state, ordinal, publisher, count, sigils: [{ nullifier, commitment, anchor, signature }], root, signature, txids, bytes }`, hex throughout, `bytes` the block's encoded length inside a batch (without the batch's 8-byte first ordinal), `txids` the transactions carrying its batch, if any. `404` for an ordinal the validator has not sequenced, or under L1 sequencing. |
| `GET /pending` | `{ queued, queued_count, in_flight }`: the first 100 nullifiers the publisher accepted, each with a receipt, and has not bundled yet, and how many it holds in all (`queued_count`, at most `[publisher] max_queue`); and the bundle it sent that no scanned block holds yet, `{ txids, nullifiers }` (`txids` empty until broadcast), or `null`. Under validator sequencing `in_flight` is always `null`: a batch in flight carries blocks `/blocks` lists as `posted`, and `queued` holds what is not sequenced yet. Validator mode reads at most 100 queue entries and the queue count, without loading historical batch bodies, including orphaned batches after a rebuild. |
| `GET /bundle/{txid}` | The publication a DA transaction carried, decoded. A bundle: `{ kind: "bundle", carrier, framing, publisher, signature, groups: [{ anchor, count, sigils: [{ nullifier, commitment, anchor, signature }] }], bytes }`; a batch: `{ kind: "batch", carrier, framing, count, blocks: [{ ordinal, publisher, bundle_signature, groups, root, signature }], bytes }`, each block's `groups` as a bundle's, `root` the ledger root after it, and `signature` the validator's over the block (the consensus version, its ordinal, bundle and root; see [batches](docs/protocol.md#batches)). The node reads a payload as a bundle under L1 sequencing and as a batch under validator sequencing. Hex throughout. `carrier` is `"annex"` or `"witness"` and `framing` the parts around the bundle in transaction order, each `{ kind, … }`: for an annex `annex_prefix` and `annex_tag` (`hex`); for a commit-reveal reveal `signature`, `key`, `op` (`name`: `OP_CHECKSIG`, `OP_FALSE`, `OP_IF`), `envelope_tag`, one `data` per push (`bytes`; the payload's bytes are not repeated), `op` `OP_ENDIF`, `control_block`. `bytes` is the annex's length, or the leaf script's. On the Mutinynet DA the node fetches the transaction and reads it as its scanner does, so carrier and bytes are what was mined, whoever published it and whatever `da_publish` is; `404` for a transaction without our txid marker or publication, `502` if the DA backend cannot be read. `429` once the node's backend lookup budget is spent (below). On the memory DA, which has no transactions, `{txid}` is the id the index gives a publication there, the height of the block that carried it, and the payload is read from the in-memory chain and shown as an annex (`404` for a block without exactly one payload). |
| `GET /publication/{nullifier}`, `GET /publications/{root}` | As on the [vRPC](#vrpc). Under validator sequencing a sigil is indexed once the batch carrying its block is scanned, under the root its block made. Authenticated history-leaf openings preserve indexing beyond sigil retention, including catch-up batches larger than retention. |

Explorer pagination under validator sequencing has both a count limit and a
360,000-byte encoded body budget (at least one block is allowed). A short
nonempty page is not an end-of-history signal; continue with `before` equal
to its final block number. `/status.sequencing` reflects the configured mode
also on scan-only nodes. Publication lookup `number` is a DA landing counter,
not an L2 ordinal. Scan-only validator `/blocks` responses carry stable canonical
ordinals and the same byte-budgeted L2 listing shape as the sequencer.
An `l1_confirmed` block's `height`, `block_hash`, `txs` and `confirmations` are
those of the earliest DA block still on the chain that carries its batch
(`/publications/{root}`): a copy of the batch in a later block does not move the
block or lower its confirmations. Under L1 sequencing `/blocks` and
`/publication/{nullifier}` keep following the latest carrier.

On a Bitcoin DA `/bundle/{txid}` reads the transaction through the backend client
the scanner also depends on, and anyone can ask for any 64-hex string with the
marker. The node therefore remembers its answers (a publication for 5 minutes, in a cache
bounded by entries and by the bytes they hold, payload and framing; an
answer larger than that bound is served but not kept; an absence for 30 seconds) and rations the lookups that reach the
backend across all callers: a burst of 10, then one per second. Beyond that a txid
it holds no recent answer for gets `429`; retry later. A publication is not kept
longer because a txid does not commit to the witness that carries it: the signer
can make two transactions with one txid and different publications, and the
answer is read again in case the backend now holds the other. A txid without the marker never
costs a lookup.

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
| `GET /status` | `{ bridge, receipt_key, depth, scripts, min_value, max_value?, gate?, claims, paid, payouts, address? }`: the bridge's x-only key (hex), the receipt key it checks pending coins against, the depth `D`, the script types it pays (`p2wpkh`, `p2wsh`, `p2tr`, `p2pkh`, `p2sh`), its minimum and, when there is one, its ceiling for one withdrawal in satoshis (the minimum is at least what a payout to any of those script types needs, the 1 sat/vB fee plus the script's dust limit: a node configured with less refuses to start), its [post gate](#post-gate) `{ issuer, epoch, key, tokens, require }` when it has one, and how many claims it holds and has paid. `payouts` is `"recorded"`, or `"broadcast"` with the `address` payouts are made from. |
| `POST /claims` | Octet-stream body: the claim. `201` acknowledged or `200` already held (including paid claims, returning the stored acknowledgement and payout without another write or payout), JSON `{ key, acknowledgement, new, state, payout? }` (`state` one of `acknowledged`, `lightning_pending`, `paid`, `expired`, `rejected`; hex throughout). `400` not a claim; `422` refused, with the reason as text: the handoff does not verify, the opening is not of the coin's recipient, the script or value fails the policy, or the value is below the payout's own fee plus the script's dust limit so that no transaction could pay it, and the bridge holds no claim for the coin (a key it already holds was admitted under an earlier policy and is not refused under a later one), the receipt is not the network's, a pending coin's exclusion root is not one this node's ledger has had (a ledger behind the wallet's has it later) or is not at the ordinal the claim states, the proof's anchor is unknown here, or the attempt cannot replace the held claim. `500` the claim could not be durably logged. |
| `POST /gated-claims` | Octet-stream body: a withdrawal token (the RFC 9578 `Token`, 146 bytes) and then the claim. Answers as `POST /claims`. On a bridge with a [post gate](#post-gate), a coin it holds no claim for is admitted only here, and the token is spent in the claim's own log record; `403` when the token is not this epoch's or is spent, and on `POST /claims` when a new coin comes with none: a status of its own, so a wallet knows the claim may be made again with another token. A held coin's retry or replacement needs no token, and one sent with it is not spent. On an ungated bridge the token is ignored. |
| `POST /tokens` | JSON `{ post, secret, requests }`: the address of a post on X, the post secret (hex, 32 bytes) and the token requests (hex, exactly the gate's `tokens` of them). `200` `{ responses }` (hex, one `TokenResponse` per request). `400` not a post address or malformed requests; `422` with the reason as text: no public post there, the post lacks the secret's code or a required text, or the account's tokens went to another wallet's requests; `503` the post could not be looked up or the issuance recorded; `429` the caller has had its share of new lookups for now (see [post gate](#post-gate)); `404` on a bridge with no gate. |
| `POST /tokens/check` | Octet-stream body: a withdrawal token. `204` if it would admit a coin the bridge holds no claim for as things stand, and always on a bridge with no gate; `403` with the reason as text when it is not this epoch's or is spent. Nothing is reserved: of two wallets told yes for one token, the second to claim is refused. A wallet asks before it makes a coin, since a coin made with a token the bridge will not take is spent all the same. |
| `GET /claims/{key}` | `{ key, script, value, acknowledgement, received_at, state, payout?, reason?, txid?, fee?, transaction_fee?, paid? }`; `404` unknown. A `paid` claim's `payout` is `{ key, script, value, recorded_at }`: what the L1 transaction carries and when the bridge recorded it. No route says where on the ledger the coin was finalised: the record is read by its key alone, and an on-chain paid claim's key is public (it is in `GET /payouts` and the payout transaction's `OP_RETURN`), so the anchor and DA height would tie an L1 payout to one ledger block for anyone. The bridge keeps them in its claim log. Once a broadcasting bridge has signed the payout transaction, `txid` names it, `fee` is the fee deducted from the withdrawal, `transaction_fee` the total mining fee, and `paid` what the script receives, in satoshis. |
| `GET /payouts` | Every on-chain payout recorded, oldest first: `{ key, script, value, recorded_at }` as in a claim's record, each with `txid`, `fee`, `transaction_fee` and `paid` once its transaction is signed. |

### Post gate

With `[bridge.gate] issuer` set a coin the bridge holds no claim for needs a
**withdrawal token**, and a public post on X earns a batch of them
(`crates/node/src/gate.rs`). The gate is there for publicity. It is not a
defence against farming: a token carries no value, it lets a coin the wallet
already holds be claimed. What bounds payouts is the payout key's balance and
the policy's `min_value` and `max_value`.

The wallet derives a post secret from its seed and writes its **post code**
in the post: `shielded-` and the first twelve hex digits of
`H("glass withdrawal post" ‖ secret)`. `POST /tokens` reveals the secret, so
only the wallet that wrote the code can claim the post. The token requests
are checked first: a body that is not exactly the gate's `tokens` requests of
its token type, for its key, each carrying a point of the group, is answered
`400` without a lookup. The bridge then looks the
post up at X's public oEmbed endpoint, building the address it asks for from
the checked handle and number alone, and takes the author from X's answer,
not from the address it was sent. X is asked about a post at most once:
a post found is remembered for as long as the bridge runs (the 10 000 most
recent), "no such post" for 20 seconds, claims that arrive together for one
post share a single lookup, and lookups of posts not asked about
before are capped at 60 a minute across all callers, beyond which
`POST /tokens` answers `503`; so claims cannot get the bridge throttled at
X. Naming a post nobody has seen costs a caller nothing, so one caller gets
6 of those 60, beyond which it is answered `429` while the rest stay for
everyone else. This raises what a flood costs and does not rule one out: ten
addresses can still spend the whole 60. A caller is the address the request
came from, an IPv6 address by its `/64`. Behind the node's own reverse proxy
every connection comes from loopback, so for a loopback peer, and only then,
the caller is the last address in `X-Forwarded-For`: the one Caddy writes,
replacing what the client sent under that name
(`crates/node/src/rpc.rs`, `Caller`). The proxy must therefore run on the
bridge's host, as the one in [`deploy/Caddyfile`](deploy/Caddyfile) does for
the other services; a proxy on another host makes all its clients one caller
with one share. It checks the code and every `require`
text against the post's first paragraph, without case, and files the
requests under `HMAC-SHA256(gate key, handle)`: one account has one batch per
epoch, and the same requests are signed again whenever they are presented,
which is how a restored wallet gets its tokens back.

Tokens are Privacy Pass privately verifiable tokens (RFC 9578, type `0x0001`,
P-384), one key per epoch, derived from `gate.key` and the epoch. The token
challenge names the issuer as issuer and origin and carries the hash of the
epoch as its redemption context. Issuance is blind: a redeemed token does
not say which post earned it. The posts are public, so who took part is
public; what the bridge cannot connect is a post and a payout script. Timing
can still connect them when a token is spent moments after it is issued and
few others are withdrawing.

`gate.key` and `gate.json` (the handle hashes and the SHA-256 of each
account's requests) live under `[bridge] data_dir`, which the gate requires.
Spent token nonces are kept in `withdrawals.jsonl`, in the `claimed` record
that admitted the coin, so no failure can spend a token without a claim or
admit a claim without one. Deleting `gate.key` and `gate.json` when an epoch
is over leaves nothing that can be tested against a handle. A different
`epoch` sets the old record aside.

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
No claim below the one-input/no-change minimum (the fee plus the script's dust
limit) is admitted, and `[bridge] min_value` may not be configured below it for
any script type paid. A claim that small in a log written before that check
stays recorded without a transaction; its
warning is emitted at most once per process, and it is skipped without chain
queries for the rest of the process. A larger claim can still fall below dust
once more inputs raise its fee. Oversized payouts are rejected before signing or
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

### Lightning payouts

With `[bridge.lightning] endpoint`, the bridge can pay BOLT11 invoices, amountless or naming exactly the coin's amount (as a Lightning address's LNURL-pay service hands out),
through a separately funded LND REST node. Configure `macaroon_file`, optional
`tls_cert`, and `fee_limit_sats` (default 10) as shown in the example config.
HTTPS is required except on loopback; credentials are read from the file and
never returned by the API. Startup checks LND's identity, network and an actual
block against the DA backend, distinguishing Mutinynet from other signets.
Use a dedicated test node with funded channels and retain its payment history:
the claim log pins that node's identity for payment recovery. This is still
unbacked demo issuance with stub recursive proofs, for test funds only.

The bridge needs a reachable LND REST endpoint. LND and its Bitcoin Core
backend may run on a server or VPS; neither requires a Mac instance. Keep
their state persistent independently of the browser wallet.

The Rust TLS client requires an end-entity server certificate (`CA:FALSE`)
whose subject alternative names cover the endpoint hostname or IP. LND's
default generated certificate is marked `CA:TRUE` and is rejected with
`CaUsedAsEndEntity`. Install a server certificate and matching private key
in LND, signed by a private CA, and point the bridge's `tls_cert` at that
CA's PEM certificate. Keep the CA private key outside the service account,
preserve the wallet and channel state when replacing TLS files, and renew
the server certificate before it expires. Do not disable TLS verification.

For stock LND v0.21.8-beta using `bitcoin.node=bitcoind` on Mutinynet, set
`bitcoin.signet=1` in LND and omit its `bitcoin.signetchallenge` and
`bitcoin.signetseednode` settings. The custom challenge and
`signetblocktime=30` belong in the compatible Bitcoin Core configuration.
The pinned btcwallet backend [detects its network from the genesis hash](https://github.com/btcsuite/btcwallet/blob/245ce39ba343/chain/bitcoind_conn.go#L378),
which all signets share, and [requires its generic Signet magic to match LND's](https://github.com/btcsuite/btcwallet/blob/245ce39ba343/chain/bitcoind_conn.go#L159).
Setting the custom challenge in LND instead makes that startup check fail.
Core still validates Mutinynet's actual chain, and the bridge independently
compares a block with its DA backend before enabling payouts.

LND's [default Signet Lightning DNS seed](https://github.com/lightningnetwork/lnd/blob/v0.21.8-beta/chainreg/chainregistry.go#L903)
is also indexed by that shared genesis. Disable automatic peer discovery and
specify a Mutinynet bootstrap peer explicitly, such as the one currently
published by the [Mutinynet faucet](https://faucet.mutinynet.com/):

```ini
[Application Options]
nobootstrap=1
addpeer=02465ed5be53d04fde66c9418ff14a5f2267723810176c9212b722e542dc1afb1b@45.79.52.207:9735

[Bitcoin]
bitcoin.signet=1
bitcoin.node=bitcoind
```

These settings accompany the operator's Core RPC/ZMQ connection settings.
The [configured peer is retried at startup](https://github.com/lightningnetwork/lnd/blob/v0.21.8-beta/server.go#L2620)
and supplies graph discovery; connecting creates no channel or payment.
It does not hardcode an outbound channel for withdrawals, whose routes use
the LND node's available Mutinynet channels.

Keep the full Core block history available for this stock-LND custom-signet
setup. Its [pruned-block fallback inherits LND's chain parameters](https://github.com/btcsuite/btcwallet/blob/245ce39ba343/chain/bitcoind_conn.go#L177)
and [uses them for P2P connections](https://github.com/btcsuite/btcwallet/blob/245ce39ba343/chain/pruned_block_dispatcher.go#L461).
With generic Signet magic, those connections cannot retrieve Mutinynet blocks
that Core has already pruned. Normal RPC/ZMQ operation does not establish
that historical recovery will work.

`GET /status` additionally returns optional `lightning` capability
`{ network, fee_limit_sats, fees_paid_by: "bridge" }`; absent or null means
Lightning is disabled. The coin's value is exactly what the invoice recipient
receives, in whole sats. The bridge pays routing fees from its own balance up
to the cap; it never subtracts them from the selected amount.

`POST /lightning/check` takes JSON `{ invoice, amount }` and answers `204` when
the signed invoice, amountless or naming exactly `amount`, is of the configured network and has at least
ten minutes of lifetime left (`MIN_INVOICE_LIFETIME_SECS`, the wait for
confirmation depth; claim admission itself requires only that it is unexpired,
since its coin is already spent), the amount meets policy, and its payment hash is neither held by another claim nor
already present at LND. Refused checks, including an unavailable payment lookup,
return `422` with a reason. This pre-spend check reserves nothing: admission checks
again and atomically reserves the payment hash for the accepted claim. Use each
invoice once, even though it contains no amount.

#### Lightning addresses

While Lightning is enabled, the bridge resolves Lightning addresses (LUD-16,
`name@domain`) through their LNURL-pay service (LUD-06) for wallets that
cannot ask it themselves: a browser reads a service only when its CORS
headers are valid, and lnurl.mutinynet.com sends `Access-Control-Allow-Origin`
twice, which browsers reject. Both routes reserve and record nothing, log
nothing, and answer `422` with a reason as text when Lightning is disabled or
the address does not resolve (the service's own LUD-06 `reason` is passed on,
control characters removed, at most 200 characters).

| Route | Returns |
|---|---|
| `GET /lightning/address/{address}` | `{ address, min_msat, max_msat, metadata }`: the address lower-cased, the least and greatest amount the service takes in millisatoshis, and its metadata verbatim (an invoice's description hash commits to its SHA-256). The callback stays with the bridge. |
| `GET /lightning/address/{address}/invoice/{sats}` | `{ invoice, metadata }`: an invoice of exactly `sats` from the service, after the bridge's value policy, the service's bounds, the invoice's signature, network, ten minutes of lifetime, amount (it must name exactly `sats`) and description hash (when it has one, of the metadata), then everything `POST /lightning/check` checks. A wallet withdraws to it as to a pasted invoice and should check it again. Sent with `Cache-Control: no-store`: an invoice is single-use, and a shared cache must never hand one to two wallets. |

What the bridge fetches is confined (`crates/node/src/lnurl.rs`), so the
routes cannot reach anything but a public LNURL-pay service: HTTPS on the
default port, a domain name with a letters-only last label (never an IP
literal) whose addresses are all public (a name resolving to any loopback,
private, link-local, shared, reserved or documentation address is refused
outright; an IPv6 address must be global unicast, `2000::/3` outside its
special-purpose blocks, so site-local and unique-local are refused too; and
the connection uses the addresses checked), no redirects or proxies, the pay request only at `/.well-known/lnurlp/{name}` and its
callback only on that domain or a subdomain of it, bodies up to 64 KiB and
10 s timeouts. Anyone can still make the bridge send those two GETs to such
a service; they are not rate-limited.

The binary claim carries a typed `Lightning { invoice, salt }` opening, with the
canonical signed invoice committed under hash domain `0x12`. Its coin leaf binds
the chosen amount. The normal handoff, pinned receipt, own-ledger verification,
acknowledgement, post gate and DA confirmation depth all still apply.

After finality the claim reports `lightning_pending`, with `payout` holding its
key, destination value and record time, and optional `reason` explaining a routing
or expiry problem. Its ledger anchor, DA height and depth stay private in the log.
`script` is empty for Lightning. A durable payment intent precedes submission;
after a timeout or restart the bridge looks up the same payment hash before
retrying. Only a verified LND success changes the claim to `paid`, with
`payout.lightning: { invoice, payment_hash, preimage, fee_msat }`. Wallets bind
that evidence to the stored invoice, amount and claim key, and check the
preimage against the invoice's SHA-256 payment hash.
Lightning payouts are excluded from public `GET /payouts`; the wallet fetches
their evidence with its opaque withdrawal key at `GET /claims/{key}`.

Invoice expiry after spending leaves an unpaid claim requiring bridge-operator
recovery. There is no automatic refund or replacement invoice. Routing failures
retain the same claim and can be retried while the invoice is valid. A timed-out
request never proves payment failed. Bridge logs created before format 1's typed
openings are refused; use a fresh data directory rather than deleting individual
payment records.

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
`glass node`: a wallet of its own that pays each social login at most once a
day (UTC) during a campaign of a fixed run of days, and, with
`[faucet] welcome_addr`, each new web wallet the app's server asks it to
welcome. A login signs in once, for its claim tokens (RFC 9578 privately
verifiable tokens, type `0x0001`): a first token, paid `[faucet] first_amount`
on any day of the campaign, and one for each day after the sign-in, paid
`[faucet] amount` on its day. A claim redeems a token with no sign-in. See
[the faucet](docs/wallet.md#faucet) for its trust model. Token requests,
responses and tokens are the RFC's `TokenRequest` (52 bytes), `TokenResponse`
(145 bytes) and `Token` (146 bytes) structures in hex, concatenated where
there are several.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ amount, first_amount, balance, providers, issuer, today, campaign, token_keys, places, created_before, welcome_amount, welcome_available }`: what a day's token and a first token pay, what the faucet holds, the logins it offers (`github`, `x`), the stable name its tokens are issued under (`[faucet] issuer`, defaulting to `[faucet] url`), today (days since the Unix epoch, UTC), the campaign (`{ start, days }`: its first day and how many it runs; `null` with none configured or once it is over), the keys its tokens are signed with (`[{ day, key }]`, a compressed P-384 point in hex: the first tokens' key under day `0`, then one for each day from the campaign's second; empty with no campaign), how many more accounts may enrol today (`null` with no limit or outside the campaign), the date an account must have been made before (`YYYY-MM-DD`, or `null`), and the welcome amount (`null` without a welcome listener). `welcome_available` is true when the listener is enabled and a new welcome fits the remaining unreserved balance, the day's share of `[faucet] welcome_budget` and queue capacity; concurrent claims or welcomes can change it before a request arrives. Clients ignore fields they do not know, and retry clients hide the welcome action if `welcome_available` is absent. |
| `GET /login/{provider}?tokens={requests}&first={day}` | Starts a login for the wallet's token requests: one `TokenRequest` for the first token, then one for each campaign day after `first`, in order, in hex; `first` is today (UTC), or yesterday in the ten minutes after midnight UTC, for requests made just before it. `303` to the provider's authorization page (authorization-code flow with PKCE; GitHub's with `prompt=select_account`, so a browser signed in there can choose another account), setting the cookie `glass_faucet_state` to the login's `state` for ten minutes (`Secure` when `[faucet] url` is https). `403` when the browser's `Sec-Fetch-Site` is present and neither `same-origin` nor `same-site`: a login starts from the app on the faucet's site. Outside the campaign it goes back to the app at once with `faucet=closed`; requests that are not those of a sign-in on `first`, or a `first` that is neither today nor, in those ten minutes, yesterday, with `faucet=request`. `404` for a provider not configured. No payment request or address is sent. |
| `GET /callback/{provider}?code=&state=` | Where the provider sends the browser back. The `state` must be a login started here, not expired or used, and equal the cookie; the code is exchanged for a token, which reads the account's id and creation date from the provider's user info; the login's token requests are then put on record for the account. Nothing is paid. Always `303` to `[faucet] app` with `faucet=` the outcome (a names sign-in's, its `state` beginning `names.`, goes back to `[names] app` instead, below): `issued` with `provider=` the login's (the requests are on record, also when the same requests were already; `POST /tokens` answers them), `claimed` (the account is enrolled with another wallet's requests), `young` with `before=` the cutoff (the account was made on or after `[faucet] created_before`; nothing is put on record), `later` (today's places are taken; there are more tomorrow), `full` (every place in the campaign is taken), `closed` (the campaign ended meanwhile), `expired` (also a login dropped for newer ones beyond 10 000 under way), `denied` (the provider reported an error, e.g. the user declined), `request`, or `failed`. |
| `POST /tokens` | Body `{ "tokens": "<token requests>" }`: one request for every key in `token_keys`, in their order. `200 { "start": day, "tokens": "<token responses>" }` when the first token's request and those for the days after some campaign day are a sign-in on record: the day of that sign-in and one `TokenResponse` for the first token and for each day after it, signed with its own key. Repeatable, and needs no sign-in: a restored wallet does not know when it signed in. `404 { "error": "unknown" }` otherwise, and once the campaign is over. |
| `POST /redeem` | Body `{ "token": "<token>", "request": "<payment request>" }`: a claim. Pays `request` `[faucet] first_amount` for an unspent first token on any day of the campaign, or `[faucet] amount` for today's unspent token. `{ "outcome": o }` with status `200` `paid` (the sigil is accepted; the proof follows through the request's courier once it lands), `409` `spent` (redeemed already: paid) or `pending` (another claim holds the token and is still being paid; it spends the token if it pays and releases it if not, so the wallet keeps it), `400` `token` (not this faucet's token, not one for today, or no campaign running) or `request` (another network, a courier other than `[faucet] courier`, or an amount other than the token's), `503` `empty` or `busy` (the last payout did not land within two minutes), `502` `failed` (the network failed before a coin was made, or the token could not be put on record: nothing is paid). Only `paid` spends the token. A claim whose answer is lost to a faucet restart is retried with the same token: `spent` if its coin was made, which the faucet then publishes, and paid as a first try if not. May take up to two minutes while an earlier payout lands, so this route's request timeout is three minutes, not the other routes' one: past it the answer is a `503` with no body, the claim itself runs on to its end, and a retry with the same token is answered `pending` or `spent`, or paid if it was released. |

On `[faucet] welcome_addr` only, a loopback address apart from the public API
above, for the wallet app's server on the same host:

| Route | Returns |
|---|---|
| `POST /welcome` | Body `{ "request": "<payment request>" }`. `202 { "queued": n, "payment_status": s, "payment_coins": [...] }` once the welcome is queued (`n` the queue's length), paid `[faucet] welcome_amount` (default ₿ 5) in a later batch, many payees on one sigil. Acceptance admits the request; publisher preconfirmation follows only after a payout is made and accepted. The background delivery worker uploads its finalised proof after the sigil lands. The faucet defers uploads while preparing or settling payouts and releases its wallet lock for each courier call. Retries of a queued recipient address return `202` without another queue entry; retries of an address already in persisted sent history return `202 { "queued": 0 }` without another payment, including pending publication or failed delivery and previous login payouts. A retry of a paid address also schedules re-delivery of proofs for its existing transfers, including already Delivered transfers whose courier entries may have expired; it never creates another coin. Proofs are built from the current account state and may differ from the first delivery, but each prepared proof is retained across failures within that recovery request. Re-delivery requests coalesce by address, with at most 1,000 pending addresses (`503 full` beyond that). A retry during active recovery does not restart it or resend completed transfers; later payouts to the same address use normal delivery. Successful transfers complete independently; preparation, upload or persistence failures remain queued only until twelve upload rounds or two minutes from the first HTTP upload, whichever comes first. A round counts only when at least one HTTP upload begins; proof preparation, wallet-lock waits, and skipped uploads spend no upload budget. Queued requests do not spend attempts or expire before their first turn. Each recovery schedules retries at least five seconds after its own preceding attempt finishes, independently of worker wake-ups for other addresses. Ready recoveries run before the normal backlog; recovery gets a bounded turn starting uploads for at most five seconds per pass, allowing in-flight uploads to finish. Normal delivery yields after five seconds only for a due recovery that is not in preparation-only backoff, and otherwise drains without a turn limit. This readiness decision is made once when the normal turn reaches five seconds and cached for the rest of that turn; a cheap generation check yields to newly admitted requests without rescanning the maps, after any in-flight upload finishes. Preparation-only failures have a separate limit of twelve failed rounds or two minutes from the first actual preparation error; reaching either limit removes the recovery. Wallet-lock waits or skipped turns with no error do not consume either budget. Only already Delivered transfers enter recovery; Pending, Confirmed and DeliveryFailed payouts remain eligible for ordinary delivery regardless of recovery requests. Expiry is checked before each transfer and immediately before its upload, including after waiting for the wallet lock. An upload already in flight may finish after expiry and have its result recorded, but no further uploads start for the expired request. A dedicated worker wakes immediately on a recovery request, releases the wallet lock during courier calls, and otherwise waits five seconds after each completed delivery pass before retrying, without catching up missed timer ticks. Recovery progress is in memory. Submit another `POST /welcome` for the same address if recovery ends without delivery or a restart interrupts it; this retries the existing transfers without another payment. A `202` acknowledges scheduling, not successful delivery. Its additive `payment_status` is the sender's admission state, decided under the queue lock: `new` for a newly queued payment; `pending` for an address already queued, or paid with a sent transfer not yet Delivered (its first delivery is under way); `redelivering` for a paid address whose transfers are all Delivered, now scheduled for proof re-delivery. None establishes receipt or credit by the recipient. The optional `payment_coins` lists all exact sent coin identifiers for this address as sorted, deduplicated 32-byte hex strings. It is captured with admission under the queue lock, includes welcome and login payouts, and is rebuilt from persisted sent history; it does not identify payout purpose or establish recipient credit. An empty list means no coin existed at admission, while omission leaves identities unknown. Sets above 10,000 coins are omitted entirely rather than truncated. The app server forwards validated metadata with `welcome: true`; clients require every exact target to be credited before settling recovery. Older clients ignore the additive field, and older faucets may omit it. No signing, keyfile, consensus or protocol encoding changes. Re-acknowledging an already Delivered transfer neither rewrites the keyfile nor emits another delivery event. Deduplication survives restart with the same faucet wallet; unpaid queues are in memory and must be requested again after restart. `400 { "error": "request" }` for a request the faucet cannot pay (as `/login`'s), `503 { "error": "empty" }` when the faucet holds less than this welcome and every one queued before it (a `202` reserves its coins), `503 { "error": "full" }` with 1,000 queued. |
| `POST /welcome-status` | Body `{ "request": "<payment request>" }`, validated as a welcome request. `200 { "payment_coins": [...] }` reads the same complete exact target set under the welcome lock without admitting a payment, reserving funds, expiring or scheduling recovery, or waiting for the wallet. Empty means no payout has been made; the field is omitted for sets above 10,000 coins. Targets include every payout kind at the address and establish neither recipient credit nor payout purpose. The response is `Cache-Control: no-store`. `400 { "error": "request" }` for an invalid request; queue capacity and balance do not gate inspection. |

The app server proxies `POST /welcome-status` to the sibling of its configured
`FAUCET_WELCOME_URL`, accepts at most 8 KiB of JSON, and forwards only a validated
complete target list after a single-use ALTCHA proof-of-work challenge. An initial
`{ request }` receives `{ challenge }`; the browser solves it with the existing
worker and posts `{ request, challenge, solution }` to the same route. Status
challenges use a separate HMAC domain and bind the exact request. Missing,
invalid, expired or replayed proofs disclose no targets and never contact the
private listener. Replay tracking is bounded and refuses lookups when full
rather than forgetting live proofs. Each client IP can redeem at most 100
lookup proofs in a rolling ten-minute window, across all requests. An IPv6
client is counted by its /64 prefix, so rotating addresses within one prefix
shares a single quota; IPv4 and IPv4-mapped addresses count singly. The limit is
checked again after verification before reserving a nonce, so concurrent proofs
cannot exceed it. Exhausted clients receive `429 { "error": "rate_limited" }`
with `Retry-After: 600`; they cannot fill the 10,000-entry shared cache alone.
The cache can still fill under traffic from many clients; it then returns 503
until retained nonces expire, preserving replay protection.
By default only the socket's peer address identifies the client and forwarded
headers are ignored. The shipped Caddy-backed services set `TRUST_PROXY=loopback`:
only loopback peers may then supply `X-Forwarded-For`, whose last address is the
actual client appended by Caddy. Enable this only behind that trusted local
proxy; direct deployments leave it unset. Client addresses are kept only in the
in-memory replay window, never logged or persisted by lookup handling.
Reads leave free wallet creations and
payout admission unchanged. This is abuse protection, not wallet ownership
verification: a holder of the address can still look up its coins after solving
the challenge. The browser still verifies receipt of every returned coin.
A missing endpoint on an older faucet remains unavailable; inspection never
falls back to `/welcome` or schedules proof delivery. This additive read-only
contract changes no signed, keyfile, consensus, or protocol encoding.

## Names

With `[names] enable = true`, `glass faucet` also serves the names service
under `/names` on its public address ([names and tips](docs/wallet.md#names-and-tips)):
a registrar binding X accounts to wallets' name keys (`H(0x16 ‖ seed)`, apart
from the contact key)
and handing out their payment requests one per lookup, and an escrow for tips
to handles no wallet has registered, one account per tip, which keeps each
claim's payout for the claimant to fetch. It works with or without a faucet
campaign. Every answer is JSON and `Cache-Control: no-store` (but a profile
picture's, below); a refusal is
`{ "error": code }`, and a body that does not parse is `400 body`, echoing none
of it. Handles are X handles, 1 to 15 letters, digits or `_`, with or without
`@`, read lowercase. Keys are x-only public keys in hex; escrow addresses are
32-byte hex; requests are bech32m payment requests. Every call that changes
the registry writes it before it answers and serves the change only once it
is written: a change that cannot be saved is `503 storage`, and no later call
sees it, nor a restart. A write that replaced the registry's file but could
not sync its directory is undone by writing the registry as served back;
the file is then read back and is what the service serves: `503 storage`
while it holds the registry as it was, the change made (and answered so) only
if putting it back failed and the file still holds the change.

**Signed calls** carry `{ handle, key, time, signature }` beside their own
fields: `signature` is BIP340 by the name key over `H(0x15 ‖ statement)`
(`glass_core::contact::names_message`), `statement` the UTF-8 line
`glass-names/1 <purpose> <handle> <time>` followed by ` <argument>` for each
of the call's arguments (`glass_wallet::names::statement`). `time` is Unix
seconds within 300 s of the service's clock. The key must be the one bound to
`handle`: `401 signature` (bad or stale), `404 not_registered`, `403 key` —
except for `tips` and `received`, which a key the handle was bound to before
may also make for the payouts of its own claims.
`register` is signed as the handle `-`, since the account is not bound yet,
and the key that signs it is the one bound; `issued` too, since it names no
handle; and `tips` and `received` may be, to reach the signing key's own
payouts under every handle.

| Route | Returns |
|---|---|
| `GET /names/status` | `{ courier, escrow_days, max_bundles, login }`: the service's courier (an escrow payment's request names it, and a claim's request must), how many days after the service took it an escrowed tip never claimed can be claimed, the most unused bundles kept for a name, and the sign-in path relative to `/names/` (`login/x`). |
| `GET /names/login/x` | Starts an X sign-in through the faucet's X login (`[faucet.x]`) and its registered callback `/callback/x`, with the faucet's PKCE, `state` and `glass_faucet_state` cookie, so the callback finishes only in the browser that started it: `303` to X. It names no key and binds nothing, so a start from another site or a link in a message is harmless. Kept apart from campaign sign-ins: no campaign rule (`created_before`, enrolment limits, campaign days) applies, and no enrolment is made or spent. The callback reads the account's numeric id and handle and ends in `303` to `[names] app` (default `[faucet] app`) with the fragment (after `#`, replacing any the app's address has, so it never reaches the app's server) `names=signed_in&code=<code>&handle=<handle lowercased>`, `code` a fresh one-time code (128 random bits, base64url, held in memory for ten minutes, at most 10 000 at once, with the account's display name from X's user info), or `names=` `expired`, `denied` or `failed`. Its `state` begins `names.` (a campaign sign-in's never has a `.`), so a callback that finds no login for it — the cookie expired or another browser's, or the login used, expired or dropped — still goes back to `[names] app` with `names=expired`, never to `[faucet] app`; the prefix chooses only between those two configured addresses, and grants nothing. A new code drops every code still outstanding for the same account or the same handle: the newer sign-in supersedes what they said. Before the code is handed out, the sign-in suspends, written to the registry first, every binding it shows stale (another account registered under its handle, and its own account's registration under another handle): lookups and `/names/key` then answer those handles `404 not_registered` until an account registers a code for them; a sign-in whose suspension cannot be saved ends in `names=failed`. |
| `POST /names/register` | Signed `register` (handle `-`), arguments the code and `true`/`false`; body adds `{ code, replace }`. Binds the account the code names to the key that signed: `200 { outcome, account }`, `outcome` `registered` (new, or already this key's; a renamed account's name moves to its new handle) or `rekeyed` (bound to another key before and `replace: true`: replaced, the bundles that key signed dropped), `account` as `/names/account`. `409 bound` for an account bound to another key without `replace`, which leaves the code for a retry; `404 code` for a code unknown, used or older than ten minutes; `400 handle`. The code is spent once the binding is written. A handle now held by another account is taken from the record that held it. The account's display name from the sign-in replaces the one kept. |
| `POST /names/lookup` | Body `{ handle }`, unauthenticated. `200 { handle, user_id, key, request, last_resort, name }`: the account's X id, its name key, its display name as the registering sign-in gave it (may be empty), and a bundle (a payment request on a fresh address of the wallet's, naming its courier and no amount, signed by `key`) that no other lookup is given, written out as used before the answer (one `used.bin` names already, which a registry behind `used.bin` may still hold, is passed over and dropped); with none left, the wallet's reusable last-resort bundle and `last_resort: true`, unless `used.bin` names that one too. `404 not_registered` for a handle no wallet has signed in with; `503 exhausted` for a registered one holding no bundle; `400 handle`. |
| `POST /names/key` | Body `{ handle }`, unauthenticated. `200 { handle, user_id, key, name }`: who a registered handle names, taking no bundle; how a sender that kept the bundle an earlier lookup gave it checks the handle still names that account and key. `404 not_registered`, `400 handle`. |
| `POST /names/account` | Signed `account`. `200 { handle, user_id, unused, last_resort, max_bundles, issued }`, `unused` and `last_resort` counting only bundles `used.bin` does not name (those it names are never handed out, and an upload drops them), `issued` the bound key's upload hint, `{ address, hint, couriers }`: the highest address its uploads named, under any account, that address's hint, and, for each courier those uploads named, newest first, at most 4 (`glass_wallet::names::ISSUED_COURIERS`), the last bundle uploaded naming it, as uploaded (a request signed by the key), or null before its first upload. |
| `POST /names/issued` | Signed `issued` as the handle `-`, no arguments (`400 handle` for any other handle). `200 { issued }`: the upload hint the service keeps for the key that signed, as `/names/account` names the bound key's, or null for none. Hints are kept by name key, not under a handle or an account, so a rekey, the handle passing to another X account, or the key being bound under other accounts since leaves a key's hint readable by that key: a wallet restored from a keyfile or backup saved before its uploads takes up the addresses senders were given for it without knowing which handle it uploaded under, and pulls from the couriers `couriers` names in requests its own key signed (`WalletService::recover_issued`), where tips to those addresses were delivered whatever courier its configuration names now. At most 8 hints are kept per X account (`KEYS_KEPT`), each counted against the account its key last uploaded under, the one uploaded there longest ago dropped first. |
| `POST /names/bundles` | Signed `bundles` with arguments `pairwise`, each of `bundles`, `last_resort` and the `last_resort` request or `-`, `issued` and the hint or `-`, `previous` and an address or `-` (`glass_wallet::names::bundles_arguments`); body adds `{ bundles: [request], last_resort: request?, issued: hint?, previous: address? }`. `issued`, 8 hex digits (`400 hint` otherwise, or if absent from an upload adding an address), is the upload's highest address's index, masked (`glass_wallet::Wallet::payout_hint`), which the service keeps for the signing key, whatever account it is uploaded under, with that address (the new `last_resort`'s if given, else the last of `bundles`) and the couriers the key's uploads named (this upload's, then those kept before, the last request naming each, at most 4), and returns in `/names/account` and `/names/issued` for a restored wallet to take up. `previous` is the address of the key's hint the wallet read (`/names/account`'s `issued`), or absent if it read none: the upload is refused `409 issued` unless that is still the key's hint. A wallet issues past the hint it read, so each upload taken names a higher address than the hint before it, and an upload delayed behind another copy's never moves the hint back: its sender reads the account again and uploads anew. A refused upload changes nothing here, so a wallet keeps the batch and uploads the same addresses again on a later top-up, as far as the key's hint shows none of them was taken since, except after `409 used`, which no upload of that batch can pass: the wallet retires the batch and uploads fresh addresses (`docs/wallet.md`, Names and tips). A request's own signature names who signed it, not its role; the call's signature names each one's role, so no one without the name key can upload a bundle in another role than its wallet gave it. Each request must be for this network, name a courier and no amount, and be signed by the handle's bound key (`400 bundle`); an address serves in one role only, once: none may be one ever handed out (by any name) or held already in either role by any name, nor be both a pairwise bundle and the last resort (`409 used`), and none repeated (`400 duplicate`); the unused bundles may not exceed `max_bundles` (`400 too_many`). A new `last_resort` replaces the old, whose address is then recorded as handed out (the held one may be uploaded again as itself). The service records every address it hands out as a pairwise bundle, and every last resort it replaces, in `used.bin` beside the registry (32 bytes each, appended and synced before the registry write that hands it out; an append cut short is cut back to the last whole record before the next), for as long as its data directory lives; every registry write names how many records `used.bin` held then and their SHA-256, and a `used.bin` that does not start with them is refused at start-up. An address `used.bin` names is never handed out again, nor taken again as the last resort. All or nothing. `200` the account as `/names/account`. |
| `POST /names/escrow` | Body `{ handle, secret, proof }`: the 32-hex-digit gift secret of the escrow account one tip to `handle` was paid to, and that tip's coin proof, encoded as a courier handoff carries it. Every tip into escrow pays an account of its own, once. The service credits the proof to its own copy of the account (a keyfile under `[names] data_dir`), verifying it as the account verifies any coin proof, and takes the account on only once it is credited: `200 { address, expires_at, new }`, the expiry `escrow_days` from now, kept with the account: it is the deadline the service honours for it from then on, whatever `escrow_days` is later set to, and an upload made again is answered with it. `new` is false for an account it holds already with this coin (an upload made again, its answer lost), whatever has become of it since. `503 retry` when the proof cannot be credited yet (the service's proof services lag behind the tip, or are out of reach): nothing is kept, and the sender uploads again. `400 proof` for a proof that does not parse or verify, or is another account's; `409 funded` for an account held with another coin; `410 spent` for an account whose key is spent (taken back, or swept and acknowledged); `410 taken_back`; `409 handle` for an account held for another handle; `429 full` past `[names] max_escrows_per_handle` held for the handle, or `max_escrows` held or claimed and not yet acknowledged in all (the sender keeps its tip and proof, and uploads later or takes the tip back at its expiry); `400 secret`; `503 storage`. A wallet counts a tip handed over only on `200`. |
| `POST /names/escrow/account` | The escrow upload above with a decimal X `user_id` (1–32 digits), for the account from a verified signup. The existing claim, listing and acknowledgement paths match the bound account ID for this escrow, even if the account later signs in under a different handle. Once claimed, the payout stays with the claiming wallet key. The regular `/names/escrow` route continues to use the handle. |
| `POST /names/tips` | Signed `tips` with one argument, the escrow the page starts after or `-` for the first page (`glass_wallet::names::tips_arguments`); body adds `{ after }` (absent, null or `-` for the first page; any other than the signed one is `401 signature`). `200 { tips: [{ escrow, amount, tipped_at, expires_at, state, payout }], next }`: one page of the escrowed tips held for the handle, in the order of their escrow addresses, those after `after`: at most 100 (`TIPS_PAGE`), ending before a tip that would take the page past 1 MiB (`TIPS_PAGE_BYTES`; a page names at least one, and a tip that alone would is listed with its payout's `handoff` null), `next` the last escrow on the page while more follow, else null; a wallet reads the pages in turn, so no number of tips makes an answer larger than the 4 MiB it reads. One account per tip, as the service's book and its copy of the account hold it — a listing looks nothing up, so it is answered at once however slow the proof services are — `amount` the tip, `tipped_at` when the service took it, `expires_at` the deadline it quoted then, `state` `waiting`, `expired` (never claimed and past `expires_at`: not swept, its sender takes it back), `taken_back` (its key spent by the sender's copy, as a claim found it: one taken back that no claim has tried since is listed `waiting`, and its claim is `410 taken_back`) or `claimed`. Tips not claimed are listed to the key the handle is bound to; a claimed one only to the key that claimed it, any other key never seeing it, with its `payout`: `{ to, amount, coin, handoff, hint }`: the address (hex) the sweep pays, its amount, its coin identifier (hex), its handoff as a courier carries it — the coin pending its sigil while the publisher's receipt is held, its whole proof once the service's copy has ratcheted on it (its poll does, every 15 s), `null` before the sweep is signed — and the claim's `hint`. A claimed tip is listed, with its payout, until that key acknowledges it (`received`), however long that takes; a taken-back one for a week, an expired one for a week past its expiry. A key the handle was bound to before, which claimed some of its tips, is listed those alone, so a listing grows only with the caller's own unacknowledged payouts. A listing never waits for the claims and the poll working on escrow accounts: a claim is verified and recorded in one step under the book's lock, which the listing reads under, so a claim verified before a listing shows there, claimed. The caller is admitted under that same hold of the lock (and so is a `received` call), so a rekey can come neither between the binding a key is admitted by and what it is shown, nor between that and what it drops. Signed as the handle `-` (as `/names/issued` is), the call is the key's own, across every handle and whatever each is bound to: it lists only the tips the signing key claimed whose payouts it has not acknowledged, under any handle, in the same pages, each naming its `handle` (present only in such a listing), and is never refused for the binding: a wallet restored where it knows none of its handles finds what it is owed by its name key alone (`WalletService::collect_owed`). |
| `POST /names/claim` | Signed `claim` with arguments `escrow`, `request` and `hint`; body adds `{ escrow, request, hint }`, `hint` 8 hex digits the service keeps with the claim and lists with its payout unread (the claimer's index of the request's address, masked under `H(0x17 ‖ seed ‖ address)`, so a wallet restored from an earlier keyfile finds the address; `400 hint` otherwise), `request` a payment request of the claimer's naming no amount and exactly the service's courier (`GET /names/status`): the sweep's coin is delivered to the courier the request names too, from the claim and from the poll's retries, so no other host is contacted on a claimant's word, as with the faucet's payouts. The service records the claim (the request's address and the key that signed it) before it signs the sweep, sweeps the account's coin to it once, and answers once the publisher's receipt is held: `200 { amount, handoff }`, `handoff` as the listing's `payout` carries it. The same claim made again (its answer lost) is answered again; any other claim of a claimed account is `409 claimed`. `404 escrow` (not one held for this handle), `410 expired` (never claimed, past its expiry), `410 taken_back` (the sender's take-back landed first: nothing is paid), `400 request`, `502 failed` (the sweep failed: if it was signed the poll finishes it to this claim, else the account is held again), `503 storage`. Whatever the answer, or none, the listing shows what came of the claim: the account waiting, or claimed with its payout to this key, or closed. Its timeout is two minutes: past it the answer is a `503` with no body, and a sweep already signed is finished by the poll. `400`, `401`, `403`, `404`, `409 claimed` and `410` are given before anything of the claim is kept, or once its sweep can no longer land (`410 taken_back`), so a wallet may name the request's address in another claim; `502 failed` and `503 storage` may come after the claim was recorded, so after those, or no answer, a wallet names that address in no other claim. |
| `POST /names/received` | Signed `received` with the escrows as arguments; body adds `{ escrows }` (at most 1 000, `glass_wallet::names::MAX_RECEIVED`, else `400 too_many`; a wallet acknowledges in batches of at most that, a page of the listing at a time). The payouts of those escrows the signing key claimed are credited: the service drops their records and keyfiles. Signed as the handle `-`, it drops those the key claimed under any handle, as a `-` listing showed them. `200 { dropped }`; escrows not held, or claimed by another key, are passed over. A wallet sends it only once a payout's coin is credited and saved, and counts a payout settled only on this `200`: until then the service still lists it (and counts its escrow against `max_escrows`), and the wallet's next collection acknowledges it again (`PayoutState::Credited { acknowledged: false }`). |
| `GET /names/profile/<handle>` | Unauthenticated, off unless `[names] profiles` is set. The X account's preview, for a sender to see whose handle they are tipping: `200 { handle, name, picture }`, `handle` in X's own case, `name` its display name (HTML entities decoded, control, invisible and direction-changing characters removed as from a registered name, at most 64 characters, may be empty), `picture` whether `/names/profile/<handle>/picture` serves one. `404 not_found` when X answers the profile page `404` (no such account); `503 unavailable` when the lookup is off, X is out of reach or answers anything else (a redirect, a rate limit), the page has no `og:title` reading `Name (@handle) on X` for this handle, or the service's outbound cap is spent; `400 handle` before any request for anything but 1 to 15 letters, digits or `_` (one leading `@` dropped). Nothing here is an X API: the service fetches `<profiles>/<handle>` itself (one GET, no cookies, no redirect followed, a 10 s deadline, at most 1 MiB read, User-Agent `glass-names-link-preview/1 (…)`) and reads the link-preview tags X serves logged out, `og:title` (the last `(@handle) on X`, so a name may hold parentheses) and `og:image`. Those tags are no contract: X may change or withhold them, and the lookup then answers `unavailable`. A name and a picture prove nothing about who holds the handle; the handle stays the identity a tip pays. The service sees which handle is looked up, as it does for every tip. Answers are held in memory only, never written: a found account (name, handle, picture bytes) for 24 h, `not_found` for 10 min, `unavailable` for 30 s; at most 2 000 handles, the oldest dropped first. Callers asking for one handle at once share one fetch, and the service fetches at most 30 profile pages a minute across all callers (answers it holds do not count): past that, `unavailable`. |
| `GET /names/profile/<handle>/picture` | The picture of a found account (as above, from the same cache or one lookup), relayed so a browser never reaches X: the bytes as X served them, with their `Content-Type`, `Cache-Control: public, max-age=86400`, `X-Content-Type-Options: nosniff` and `Content-Security-Policy: default-src 'none'`. It is fetched with the page, once per lookup, only from `og:image` over https on the host `pbs.twimg.com` exactly (or, against a `profiles` base other than `x.com`, such as a test's stub, that base's own scheme, host and port), following no redirect, at most 512 KiB, and only as `image/jpeg`, `image/png`, `image/gif` or `image/webp` (never SVG); anything else leaves the account with no picture. `404 not_found` for no such account or none relayed, `503 unavailable` and `400 handle` as above. |

### Listener invitations

With the names service and X provider configured, `GET /names/invites`
returns `{ enabled: true }`. Invitation state lives in a separate
`invites.json` in the names data directory. An invitation opens for 24 hours,
holds at most 25 accounts, and is retained for seven days from creation. The
service keeps at most 1,000 invitations. A join and a close serialize under
the same lock and persist before returning success. Unreadable invitation
storage disables invitation endpoints while the names service continues
serving tips and claims.

| Route | Behavior |
|---|---|
| `POST /names/invites/host` | `{ id, secret, action }` with a random 32-byte host secret in lowercase hex and a public ID equal to the first 16 bytes of the SHA-256 of that hex string, also in lowercase hex. Actions `create`, `review` and `close` return `{ closed, count, signups }`. An open invitation returns an empty `signups` array. Closing returns the frozen list of `{ user_id, handle, name }` rows. Repeating create or close with the same credentials returns the current state. The service stores the hash of the host secret. Unknown invitations and invalid host credentials both give `404 invite`. |
| `GET /names/invites/{id}` | Public status. Returns `{ open: true }`, `409 closed`, or `404 invite`. The public ID grants no access to host controls, counts or names. |
| `GET /names/invites/{id}/login` | Starts the existing X OAuth and PKCE flow for this invite. The browser-bound callback redirects to the configured wallet with `#invite=<id>&signup=verified&join_code=<code>` or a failure outcome. The code is in memory for ten minutes and scoped to the invite. The callback verifies the account without joining or linking a wallet. |
| `POST /names/invites/join` | `{ id, code }`, explicitly submitted by the listener. Returns `{ joined: true }`. A second signup by the same verified X account is idempotent while open, including after a rename. Returns `401 sign_in` for an invalid, expired or wrong-invite code, `409 closed` after close or signup expiry, and `429 full` when the list is full. |

The invitation endpoints handle only signups. The host confirms funds through
the wallet's saved tip batch.
