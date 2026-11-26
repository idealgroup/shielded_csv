# HTTP API

One service per config section, each on its own `addr` (defaults: publisher
`:8080`, vRPC `:8090`, archive `:8100`, courier `:8110`, validator `:8120`,
explorer `:8130`, bridge `:8150`, and `glass faucet`'s own process `:8140`).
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
root they verify under. In every bincode body, request or response, a string or
byte-buffer length that the bytes received do not back fails the decode
before anything is allocated for it
([protocol](docs/protocol.md#bincode-values)). The vRPC and archive hold no key and sign nothing: a
response is a hash-only proof, and the client has the root it names signed by
the [validator](#validator) it pins. Each response that names a root is wrapped
in an `AttestedResponse { response, consensus, attestation }` (`crates/core/src/validator.rs`):
`consensus` is the `Consensus` the serving node's ledger runs, which a client
compares with its own before anything else and refuses on a mismatch;
`attestation` is the validator's `SignedRoot` over that root when the serving
node has it — its own signature if it runs the validator, else one fetched
from `[validator] url` and cached — and `None` otherwise. A node relays a
fetched signature only from a validator whose `RootAttestation` names the
node's own consensus and DA marker and whose signature is the one of the
validator key the node pins (`[validator] pubkey`, required with `url`),
under the node's own network identity; across a mismatch, or for a signature
by any other key, its proofs go out with `None` and nothing is cached. A client uses `attestation` only if it is the pinned key's over exactly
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
This layer reports consensus version 20: origin-bound replay from version 9,
prepared sigils from version 10, withdrawal commitments, claims and bridge
acknowledgements from version 11, typed on-chain/Lightning withdrawal openings
from version 12, validator batches that carry each block as a signed bundle
from version 13, and from version 14 a tag on every hashed byte string,
counted sigil roots, and the network identity in the genesis leaf and in the
validator's root and block signatures. Version 15 commits each address to
its own key. Version 16 half-aggregates the account
signatures, per bundle under L1 sequencing and per batch under validator
sequencing, and binds the anchor and public nonce in each inclusion leaf.
Version 17 binds the configured uniqueness window in the account,
prepared-sigil and coin proof statements, and every verifier checks it
against its own configured window. Version 18 hashes with SHA3-256 in the
MORPS fresh-sponge format; it changes every hash, root and signature.
Version 19 binds payment requests and detached handoffs to the deployment.
Version 20 makes an address the blinded ID alone; its key only names the
courier mailbox.
Versions 7 and 8 already identified
earlier prepared-payment and withdrawal networks and are refused, as is version 6
replay history that may contain publications before its configured scan origin.
The sidecar is format 23; older data directories must be re-synced.
See [Consensus version](docs/consensus.md#consensus-version).

## Publisher

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, pending, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, root }`: the queue length, the consensus, the DA marker, the configured replay origin (`null` when unset) and the root (hex) of the ledger sigils are admitted against. A wallet compares the consensus with its own before it signs a sigil for this publisher and refuses a mismatch. It reads `root` only to choose, among roots it holds attested, one the publisher will take when it replaces a stale sigil. |
| `POST /tx` | Submit a wire-encoded `Transaction`; `200` once the sigil is accepted, which makes it certain to be ingested, with the 64-byte BIP340 receipt promising so, signed by the publisher key under L1 sequencing and by the validator key under validator sequencing (octet-stream; `receipt_message` in `claim::sigil`) — the same sigil again is accepted again, with the same receipt, while it is held and its anchor is still admissible. Accepted means durable only when the node has a `data_dir` (`[archive]`, `[vrpc]` or `[publisher]`); without one the queue and publication log live in memory and a restart forgets them. Refusals start with a code word: `400` malformed/bad proof or signature; `409 in-ledger` this sigil is in a block of the current uniqueness window, checked first, so a sigil that landed is reported so however old its anchor while that window holds its block; or another sigil spent the nullifier for the next block; the text after the code word says which, and a wallet still confirms it with a publication proof; `409 conflict` a different sigil under the nullifier is queued or in flight and its anchor is still admissible (or is a root the publisher does not know yet); once the held sigil's anchor is older than the ledger's last `A` roots it no longer blocks a replacement, and is itself answered `422 stale`, or `409 conflict` once a replacement is held ([publisher admission](docs/consensus.md#publisher-admission)); `422 stale` anchor older than the ledger's last `A` roots, so no block would accept it; `429 backlogged` too many bundles ahead for the anchor to stay admissible (queued sigils and bundles in flight whose anchors have all expired are not counted), or the queue holds `[publisher] max_queue` sigils already (default 10 000) — resend later. `507 persistence-required` an ephemeral validator publisher has exhausted its 8 MiB encoded signed-history budget; this is permanent for that process, so do not retry automatically. The browser remembers the pause across tabs and reopen and offers an explicit retry of the saved pending transaction. Configure a data directory for continued operation; already accepted work and duplicate receipts remain available. A restart of an ephemeral node loses its signed state. `503 behind` anchor is a root this publisher has not seen yet (it may be behind the vRPC that signed it) — resend later. A `503` with an empty body is the 60 s request deadline, not a refusal: the outcome is then unknown. Admission that was still waiting for the publisher is cancelled; admission that had begun, or that takes the publisher in the very moment the deadline passes, runs on to its end. Resend the same signed transaction. If it was accepted and is still queued or in flight, the answer is the same receipt; if it has landed since, it is `409 in-ledger`, and the publication proof (`GET /inclusion/{nullifier}/{anchor}` on the vRPC or archive) shows whether the sigil that landed is this one, which is how the wallet tells its own landed sigil from another copy's. It can also be `422 stale` once the uniqueness window no longer holds the block it landed in, so a `422` after an unknown outcome does not show that the first submission failed: check for a matching publication first. The wallet re-signs only once it has proof that the sigil is absent from the `A` blocks after its anchor, which a landed sigil has none of, so it keeps the signed candidate. |

## vRPC

Non-inclusion and inclusion proofs within retention `B'`; same routes for pruned and full shapes.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, tip_height }` |
| `GET /non-inclusion/{nullifier}` | Unspent *now* (window SMT), under the vRPC's tip root — used by `receive` to obtain the root the validator is asked to attest and the sender's anchor is checked against; `publish` gets the same statement as the last tile of its lifetime range. Wallet `init` creates an account offline. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Tiled lifetime-uniqueness range from the account anchor root `{anchor}` to the tip — fetched by `publish` with the wallet's own anchor; the response opens the anchor's newest block under that root and ends at the newest leaf of the root it names. `404` if the anchor is not in the vRPC's history or an older hop is out of reach (use archive). |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | The same, ending at the root `{end}` and verifying under it. For [PrepareSigil](docs/spec.md#prepare-sigil), `{end}` must be the sigil's signed anchor. |
| `GET /inclusion/{nullifier}` | First retained occurrence of the nullifier, for inspection. |
| `GET /inclusion/{nullifier}/{anchor}` | First retained publication strictly after the prepared sigil's exclusion root. Use `?inclusive=true` for an account-lifetime lookup starting at the anchor's block. The proof opens the accepting block as the newest leaf under its publication root. An earlier occurrence may have been pruned. Check the proof against the requested admissible interval and use the archive when the vRPC lacks the needed occurrence. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/deadline` | A `CandidateExpiryResponse`: absence from the blocks strictly after `{anchor}`'s newest (ordinal `t`), ending at the earlier of the tip and the candidate's last admissible history ordinal `t+A`, with a consistency proof from `{anchor}` to the returned root. Block `t` is not opened, so the proof is served after it leaves retention. A service past the deadline that can no longer rebuild the window there ends the proof at its tip instead, while the tip is within `B` blocks of `t`. To expire a candidate, authenticate the returned root and verify that the response covers at least `A` blocks. `404` supplies no evidence of absence. |
| `GET /consistency-roots/{from}/{to}` | History-MMR append-only proof between two roots — anchors a newer root to a trusted one; `404` if either root is not in the vRPC's history. The proof carries 32 bytes for every block between the roots and its span is not bounded, since a wallet crosses a gap in one proof or not at all ([status](docs/status.md)). With `?max_leaves={n}` the caller bounds it: `422` if the roots are more than `n` blocks apart, which a wallet uses where it would reject a longer extension anyway. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications: the latest carrier scanned, so after a DA reorganisation the block that carries the bundle now, and after a copy of the bundle in a later block, that copy. A display location only; confirmation depth is counted from `/publications/{root}` — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. With `?root={root}`, the result locates this nullifier's occurrence in the ledger block at that root: its carrier in the earliest complete indexed block, or, while no complete block is indexed (a reorganisation restored only some of a block's carriers), the latest verified carrier of that sigil under the root. Like the unqualified form it is a display location, not depth evidence. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the earliest DA block, among those still on the chain the node scanned, whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed, the next complete one then taking over. Under validator sequencing, the carried block's ordinal, ordered sigils, root and validator signature must match the node's accepted history. An exact copy of the carriers in a later DA block, which anyone can post, is a valid carrier but never replaces this location: it is what the bridge counts withdrawal depth from, so a copy cannot make a block look younger. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

## Archive

Full history, any gap. Standalone `Archive` or co-located `FullVrpc`.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, tip_height }` |
| `GET /tip` | An `AttestedResponse<TipResponse>`: `{ root, tip_height }`, the ledger's current root and last ingested DA height, with the validator's signature over the root when the node has it. The same size whatever the history. A wallet whose vRPC is out, ahead of the validator or behind the root the wallet holds asks here for a current root, then for the consistency proof from its own. |
| `GET /inclusion/{nullifier}` | First occurrence of the nullifier over full history, for inspection. Two levels: a path from the leaf `H(0x25 ‖ nullifier ‖ cm(σ) ‖ anchor ‖ nonce ‖ publisher)` to its block's sigil-tree root, then the block's history leaf at its ordinal. Carries the account-state commitment, anchor, public nonce and publisher the leaf is recomputed from, so it attests which transition landed, who published it, and in which block. The response's root is the one the ledger had right after that block, of which the block is the newest leaf — the root an account ratcheting on the sigil anchors at — however far the tip has moved since. The vRPC serves the same response within its retained blocks; the archive serves it over any gap. |
| `GET /inclusion/{nullifier}/{anchor}` | First publication strictly after the named root over all archived history. Use `?inclusive=true` to include the anchor's block. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/deadline` | Historical candidate expiry proof, with the same verification as for vRPC. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Range non-inclusion from the anchor root, any gap. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | Range non-inclusion from the anchor root ending at `{end}`, any gap. |
| `GET /consistency-roots/{from}/{to}` | History-MMR consistency between two roots, any gap, or at most `?max_leaves={n}` as on the vRPC. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications: the latest carrier scanned, so after a DA reorganisation the block that carries the bundle now, and after a copy of the bundle in a later block, that copy. A display location only; confirmation depth is counted from `/publications/{root}` — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. With `?root={root}`, the result locates this nullifier's occurrence in the ledger block at that root: its carrier in the earliest complete indexed block, or, while no complete block is indexed (a reorganisation restored only some of a block's carriers), the latest verified carrier of that sigil under the root. Like the unqualified form it is a display location, not depth evidence. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the earliest DA block, among those still on the chain the node scanned, whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed, the next complete one then taking over. Under validator sequencing, the carried block's ordinal, ordered sigils, root and validator signature must match the node's accepted history. An exact copy of the carriers in a later DA block, which anyone can post, is a valid carrier but never replaces this location: it is what the bridge counts withdrawal depth from, so a copy cannot make a block look younger. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

## Validator

Root attestation, and the only service that holds the root-signing key. It
reads the ledger of the node it runs in.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ validator }`: the x-only public key clients pin. |
| `GET /root/{root}` | `RootAttestation { signed, consensus, marker }`: the `SignedRoot` over exactly `{root}`, if this node's ledger has had it: its tip or any earlier root, with the ledger's `Consensus` and DA marker. `404` otherwise: the validator is behind the node that served the proof, or that node's root is not the ledger's. A signature states that the root was in the validator's history, not that it is the tip. It is over the root together with the ledger's network identity (`H(0x2d ‖ network ‖ root)`, see [network identity](docs/consensus.md#network-identity)), so it verifies only for a client configured with that network's consensus settings, DA marker and publisher key (under validator sequencing the validator key, which is the publisher there). `consensus` and `marker` are unsigned labels: a wallet compares the consensus first, to report a mismatch as one, and then verifies the signature under its own identity; a node relaying signatures from `[validator] url` relays none made under another consensus, marker or network identity than its own, or by another key than the `[validator] pubkey` it pins. |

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
| `GET /block/{ordinal}` | Under validator sequencing, one ledger block as the validator signed it, whether or not a batch carries it yet: `{ kind: "block", state, ordinal, count, sigils: [{ nullifier, commitment, anchor, signature }], root, signature, txids, bytes }`, hex throughout, `signature` the validator's (the validator is the block's publisher, so the block has no publisher field), `bytes` the block's encoded length inside a batch (without the batch's 40-byte header: its 8-byte first ordinal and 32-byte aggregate response), `txids` the transactions carrying its batch, if any. `404` for an ordinal the validator has not sequenced, or under L1 sequencing. |
| `GET /pending` | `{ queued, queued_count, landed, in_flight, additional_in_flight, in_flight_count }`: the first 100 nullifiers the publisher accepted, each with a receipt, and has not bundled yet, and how many it holds in all (`queued_count`, at most `[publisher] max_queue`); a queued sigil whose anchor expires is dropped with the block that expires it, so the queue lists only what can still land; `landed`, a map from a nullifier a bundle lists as `expired` to where its replacement landed, in the shape of a `/publication/{nullifier}` answer: the carrier, where it lands now, of the first sigil under the nullifier that a ledger block at or after the newest expired anchor listed for it accepted, by ledger ordinal, not DA height (an earlier use of the key, which consensus allows again after `B` blocks, is left out, even carried again later; found from the publication index, so a replacement that has left the uniqueness window is still found while the index holds its carrier. If a reorganisation removes that carrier, the key is omitted from `landed` until a carrier of the same acceptance is available again); and the oldest signed L1 bundle awaiting ingestion, `{ id, txids, nullifiers, expired }` (`id` the digest of the bundle's signed bytes, hex, which tells listed bundles apart: two can hold the same nullifier; `txids` empty until broadcast; `expired` those of `nullifiers` whose sigils' anchors have expired, which the bundle still carries but consensus will refuse, so they are not pending and a replacement under the same nullifier may be queued, in flight or landed), or `null`. `additional_in_flight` lists the next bundles in publication order with the same fields, so that at most 8 bundles are listed in all; `in_flight_count` is how many await ingestion, listed or not. The explorer page’s pending total is `queued_count` plus the sigils in the listed bundles that are not `expired`: exact unless bundles are left out, and then shown as a lower bound. It shows a wallet key as preconfirmed or in the mempool only while a sigil under it can still land, and as expired when the lists name it only as expired and are complete; while they are cut short its replacement may be among what is left out, and it is shown as not located yet. While either count exceeds what is listed, and before `/pending` has first answered, the page asks `/publication/{nullifier}` for none of the wallet’s keys, since a key missing from the lists may still be pending. It never asks for a key the lists name, expired or not, broadcast or not: the publisher holding it is public, and the request would only tell the server whose key it is. An expired key's replacement is found from `landed` instead, and the page reads that publication's `/bundle/{txid}` only when the reader opens the row, not for the row a wallet link opens by itself: a bundle of one sigil would name the key by its transaction. Under validator sequencing the list is empty, the count 0 and `in_flight` always `null`: a batch in flight carries blocks `/blocks` lists as `posted`, and `queued` holds what is not sequenced yet. Validator mode reads at most 100 queue entries and the queue count, without loading historical batch bodies, including orphaned batches after a rebuild. |
| `GET /bundle/{txid}` | The publication a DA transaction carried, decoded. A bundle: `{ kind: "bundle", carrier, framing, publisher, signature, response, groups: [{ anchor, count, sigils: [{ nullifier, commitment, anchor, nonce }] }], bytes }`; `response` its one BIP 458 aggregate; a batch: `{ kind: "batch", carrier, framing, count, response, blocks: [{ ordinal, groups, root, signature }], bytes }`, `response` the batch's one BIP 458 aggregate over every sigil of every block in order, each block's `groups` as a bundle's (a block's body is its groups alone, with no publisher key, signature or response of its own), `root` the ledger root after it, and `signature` the validator's over the block (its network identity, ordinal, body and root; see [batches](docs/protocol.md#batches)), the only signature over a block: under validator sequencing the validator is the publisher. The node reads a payload as a bundle under L1 sequencing and as a batch under validator sequencing. Hex throughout. `carrier` is `"annex"` or `"witness"` and `framing` the parts around the bundle in transaction order, each `{ kind, … }`: for an annex `annex_prefix` and `annex_tag` (`hex`); for a commit-reveal reveal `signature`, `key`, `op` (`name`: `OP_CHECKSIG`, `OP_FALSE`, `OP_IF`), `envelope_tag`, one `data` per push (`bytes`; the payload's bytes are not repeated), `op` `OP_ENDIF`, `control_block`. `bytes` is the annex's length, or the leaf script's. On the Mutinynet DA the node fetches the transaction and reads it as its scanner does, so carrier and bytes are what was mined, whoever published it and whatever `da_publish` is; `404` for a transaction without our txid marker or publication, `502` if the DA backend cannot be read. `429` once the node's backend lookup budget is spent (below). On the memory DA, which has no transactions, `{txid}` is the id the index gives a publication there, the height of the block that carried it, and the payload is read from the in-memory chain and shown as an annex (`404` for a block without exactly one payload). |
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
verifies the handoff as a payee would, under the window of the node's own
ledger consensus (a handoff stating another window is refused; a stored claim
under another window prevents the node starting, with exit status 78, as
described below), that the opening commits to the coin's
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
index, so under validator sequencing once the batch landed) records the on-chain
payout or marks the claim `lightning_pending`. Every record is appended to
`withdrawals.jsonl` under `[bridge] data_dir` and synced before it takes effect.
Startup truncates only an unterminated final record. Corrupt complete records
still fail startup, as does a stored claim whose handoff the bridge's prover
does not verify under the ledger's window: a log is bound to the verifier that
admitted its claims, and no record is dropped, so payout recovery and
duplicate-payment protection are kept. No Lightning payment is sent for a claim
the prover rejects.

| Route | Returns |
|---|---|
| `GET /health` | `200 OK`; `503` after a claim-log write failure, with restart required. |
| `GET /status` | `{ bridge, receipt_key, depth, scripts, min_value, max_value?, gate?, claims, payouts_recorded, paid, payouts, address? }`: the bridge's x-only key (hex), the receipt key it checks pending coins against, the depth `D`, the script types it pays (`p2wpkh`, `p2wsh`, `p2tr`, `p2pkh`, `p2sh`), its minimum and, when there is one, its ceiling for one withdrawal in satoshis (the minimum is at least what a payout to any of those script types needs, the 1 sat/vB fee plus the script's dust limit: a node configured with less refuses to start), its [post gate](#post-gate) `{ issuer, epoch, key, tokens, require }` when it has one, and counts of all claims (`claims`), recorded on-chain payouts (`payouts_recorded`) and settled Lightning payments (`paid`). `payouts` is `"recorded"`, or `"broadcast"` with the `address` payouts are made from. |
| `POST /claims` | Octet-stream body: the claim. `201` acknowledged or `200` already held (including recorded payouts and settled Lightning claims, returning the stored acknowledgement and outcome without another write or payout), JSON `{ key, acknowledgement, new, state, payout?, reason? }` (`state` one of `acknowledged`, `payout_recorded`, `lightning_pending`, `paid`, `expired`, `rejected`; hex throughout; `reason` on an `acknowledged` claim is what it waits for when that is not its sigil landing with depth, see below). `400` not a claim; `422` refused, with the reason as text: the handoff does not verify, the opening is not of the coin's recipient, the script or value fails the policy, or the value is below the payout's own fee plus the script's dust limit so that no transaction could pay it, and the bridge holds no claim for the coin (a key it already holds was admitted under an earlier policy and is not refused under a later one), the receipt is not the network's, a pending coin's exclusion root is not one this node's ledger has had (a ledger behind the wallet's has it later) or is not at the ordinal the claim states, the proof's anchor is unknown here, or the attempt cannot replace the held claim. `500` the claim could not be durably logged. |
| `POST /gated-claims` | Octet-stream body: a withdrawal token (the RFC 9578 `Token`, 146 bytes) and then the claim. Answers as `POST /claims`. On a bridge with a [post gate](#post-gate), a coin it holds no claim for is admitted only here, and the token is spent in the claim's own log record; `403` when the token is not this epoch's or is spent, and on `POST /claims` when a new coin comes with none: a status of its own, so a wallet knows the claim may be made again with another token. A held coin's retry or replacement needs no token, and one sent with it is not spent. On an ungated bridge the token is ignored. |
| `POST /tokens` | JSON `{ post, secret, requests }`: the address of a post on X, the post secret (hex, 32 bytes) and the token requests (hex, exactly the gate's `tokens` of them). `200` `{ responses }` (hex, one `TokenResponse` per request). `400` not a post address or malformed requests; `422` with the reason as text: no public post there, the post lacks the secret's code or a required text, or the account's tokens went to another wallet's requests; `503` the post could not be looked up or the issuance recorded; `429` the caller has had its share of new lookups for now (see [post gate](#post-gate)); `404` on a bridge with no gate. |
| `POST /tokens/check` | Octet-stream body: a withdrawal token. `204` if it would admit a coin the bridge holds no claim for as things stand, and always on a bridge with no gate; `403` with the reason as text when it is not this epoch's or is spent. Nothing is reserved: of two wallets told yes for one token, the second to claim is refused. A wallet asks before it makes a coin, since a coin made with a token the bridge will not take is spent all the same. |
| `GET /claims/{key}` | `{ key, script, value, acknowledgement, received_at, state, payout?, reason?, txid?, fee?, transaction_fee?, paid? }` with the same states as `POST /claims`. `404` unknown. See payout evidence below. |
| `GET /payouts` | Every on-chain payout recorded, oldest first: `{ key, script, value, recorded_at }` as in a claim's record, each with `txid`, `fee`, `transaction_fee` and `paid` once its transaction is signed. |

Both claim routes use `payout_recorded` for a recorded on-chain payout,
including on a record-only bridge. Its `payout` contains `{ key, script, value,
recorded_at }`. Once the bridge has durably logged a signed transaction, the
claim lookup and payout list include its `txid`, the withdrawal fee (`fee`),
the total mining fee (`transaction_fee`) and the amount the script receives
(`paid`), in satoshis. These fields describe the signed transaction and may
appear before broadcast. The claim's state remains `payout_recorded` through signing,
broadcast and confirmation. The reply is unsigned, and the wallet
reports this state as the bridge's word: it checks the payout's key, script and
value against its own withdrawal and does not look for the transaction on L1
([wallet](docs/wallet.md#withdrawals)). The `paid` claim state means verified Lightning
settlement. See [Lightning payouts](#lightning-payouts).

The bridge keeps the coin's ledger anchor and DA height in the claim log.
The withdrawal key appears in the public payout list and the transaction's
`OP_RETURN`, so revealing the ledger location would link the payout to one
ledger block.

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

Broadcast mode requires `[bridge] data_dir` so recorded payouts and signed
transactions survive restarts. This is checked before backend startup and
catch-up.
The bridge holds an exclusive lock on `withdrawals.lock` in that directory
before reading or repairing `withdrawals.jsonl`. A second opener fails after
waiting about a second, which covers a lock whose release lags the previous
holder's close (a child process may briefly hold a copy of the lock's file
descriptor). The lock is released when the store closes, including on startup
errors. The lock file remains on disk and must not be removed while a bridge is
running.
The bridge payout key must derive a different P2TR funding script from the DA
key. Opposite secret scalars are rejected too: they derive the same address.

A bridge with `[bridge] payout_secret` pays from that key's P2TR key-path
address, which stands in for the spec's bridge script: it is a single hot key,
and its balance is whatever was sent to it, unrelated to the ledger's unbacked
value. Each recorded on-chain payout gets at most one signed transaction,
with the following outputs.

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
shortfall is reported once per process. The bridge retries funding each pass.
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
rolled back: a reorganisation that removes a recorded payout's sigil block
leaves the transaction standing, and one that conflicts a logged payout's inputs
needs an operator. On an RPC backend the bridge keeps its own watch-only wallet,
`glass-coins-bridge`, for the address.

A pending claim stays `acknowledged` while its publication is unresolved. The
bridge checks canonical occurrences strictly after the sigil's exclusion
endpoint through its last admissible block, `A` (`max_anchor_age`) L2 blocks
later. A matching publication in that last block still goes through proof
completion and the confirmation depth check. A different sigil under the
same key in that interval makes the attempt `rejected` once its inclusion
proof verifies. The bridge marks the claim `expired` when a window proof or
the committed sigil records establish absence in every admissible block. If
pruning or a read failure leaves the evidence unavailable, the claim stays
`acknowledged` for retry.
Any unpaid pending claim can be replaced with a verified later pending handoff
or a completed proof. A completed proof can be replaced only when its anchor
lacks complete publication evidence and the replacement proof's anchor has it;
different proof bytes alone do not append another claim record. This also
covers superseded sigils and completed claims waiting for absent or rewound
publication evidence. A recorded on-chain payout or settled Lightning payment
makes the claim final.

A completed proof is paid once the DA block that carried the whole ledger
block at its anchor has depth, and the publication index knows that block
only when it indexed every carrier of it together: not for an anchor that is
no block's own root, a block the index holds only some carriers of (a
reorganisation that did not land it whole again), or an index entry written
before completeness was recorded. Such a claim stays `acknowledged`, since
its coin may be as good as any other, and is not waiting for confirmations:
it reports `reason` saying that no complete publication of its anchor's
block is indexed. It settles with no further request if the index comes to
hold the block, and its wallet can replace it at any time with a completed
proof at an indexed anchor. The reason is kept in memory, set by the first
settlement pass after a start. A held completed proof is verified once per
process and costs one index lookup a pass after that.

Three locks decide what settlement may count. The **vRPC lock** (the vRPC service's, which
proof requests take) is held sixteen claims at a time while pending handoffs
are weighed against the ledger, released between batches and never held
across a log write, so a long list of unsettled claims does not keep proof
serving waiting. The **shared ledger lock** (the ledger's own, which every
scanner commits and rewinds the scan trail through, a publisher's scanner
included) is taken only to read the scan trail, never across a log write.
The **rewind guard** is held by the scanner across both steps of a
reorganisation rewind (the publication index's, then the scan trail's),
released before it reads anything from the DA layer, and by
settlement from reading a claim's depth to logging its payout, so a payout is
never decided on a half-done rewind or logged after one landed. Ordinary
commits only add depth and are not held off.

A publication's confirmations are counted to the scan trail's last block,
not to the highest height ever scanned, which a reorganisation leaves at the
abandoned tip. Its DA block must be on the trail when it is at or above the
trail's oldest block. The trail holds the last 25 scanned blocks, the deepest
reorganisation a node repairs on its own; a carrier older than that is
counted without the trail check, and a ledger with no trail (one fed blocks
directly, as tests do) is counted to its last height. A carrier indexed ahead
of the scan (as a deferred replay indexes it) has no confirmations until the
scan reaches it, and is not reported as missing.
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
request never proves payment failed. The bridge store is format 3, whose
claims carry window-bound coin proofs and whose settlement of a pending coin
keeps the coin proof it completed. On every open and before paying, the
bridge re-decides each stored claim with its prover under its consensus
window, and for a settled pending coin the completed proof that authorised the
payout too. A format-3 log with any claim its prover does not decide, or whose
claims or completed proofs do not decode under its proof encoding, stops the
node with exit status 78 (`EX_CONFIG`). That has two causes the node cannot
tell apart: the log was written under another verifier (a different proof
system, encoding or consensus window), or its claim bytes were corrupted under
this one. Either way a single such record prevents startup, including a claim
proved under a window other than the ledger's, and no ledger rebuild changes
that: an operator restores the log or runs the verifier that wrote it. Stores of any other format are refused with the stale-data
status 65, including format-1 and format-2 stores (even with no claims) and
logs created before format 1's typed openings; use a fresh data directory
rather than deleting individual payment records.

## Courier

Persistent mailboxes on default port `:8110`, each named by its mailbox
`H_addr(Q, b)` (`{mailbox}` in the routes): one per mailbox opening, so an
address `b` may have several, one for each key `Q` paired with it. Access
to each is by its own key `Q`, not by ownership of `b`. Mailboxes and
entry ids are 64-character hex digests; an entry's id is the hash of its
stored envelope. Posts are open; every other mailbox route, and backup reads,
carry `Authorization: Mailbox <hex(subject ‖ t ‖ sig)>` (`glass_core::courier`,
spec "Mailbox access"): `subject` is the 64-byte mailbox opening `Q ‖ b`
(the backup key for a backup read), `t` the Unix time as 8 big-endian bytes,
and `sig` a BIP340 signature by `Q` over the courier's origin, the
uppercase method, the request's path and query as received, and `t`. The
courier answers `401` unless `H_addr(Q, b)` is the path's mailbox, `t` is
within 300 s of its clock and the signature verifies; it keeps no state for
this. Every response carries a `Date` header for a wallet whose clock
disagrees.

| Route | Returns |
|---|---|
| `GET /health` | `200`, `OK` |
| `POST /{mailbox}` | Unauthenticated; octet-stream body: the 64-byte mailbox opening, then the envelope. `201` JSON `{ id }`, the same whether or not the envelope was already held. `400` bad mailbox, an opening that does not hash to it, or an empty envelope; `413` body over `MAX_PROOF_BYTES`; `507` mailbox or store full; `500` I/O error. |
| `GET /{mailbox}` | Signed. `200` octet-stream: an envelope sealed to the mailbox key (`Purpose::List`, the node's network prefix) holding JSON `{ entries: [{ id, size, posted_at }] }` in the order they were posted, oldest first: `posted_at` is the posting time in Unix seconds, or one second after the mailbox's newest entry if the clock is not later, so each entry's is later than those before it. An entry expires a TTL after it was posted, whatever `posted_at` it is listed under. An unknown mailbox is empty. `400` bad mailbox; `401`; `500` I/O error. |
| `GET /{mailbox}/{id}` | Signed. `200` octet-stream envelope as posted, or `404` absent/expired. `400` bad mailbox or id; `401`; `500` I/O error. |
| `DELETE /{mailbox}/{id}` | Signed. `204`, also when the entry is already gone. `400` bad mailbox or id; `401`; `500` I/O error. |
| `POST /list` | Body: `t`, then `Q ‖ b ‖ sig` for each of at most 256 mailboxes, each `sig` over method `POST` and target `/list`. `200` JSON `{ lists: [hex envelope] }`, one per mailbox in order, each as `GET /{mailbox}` returns for the mailbox `H_addr(Q, b)`. `401` if any entry fails (nothing is listed); `400` malformed or over 256 entries. |
| `PUT /backup/{key}` | Signed in the body, no header; octet-stream body: the 32-byte SHA-256 digest of the backup it replaces (all zero for the first), a 64-byte BIP340 signature by `key` over `backup_message(origin, previous, backup)`, then the backup. `204` stored; `400` bad key or short body; `403` bad signature; `409` the courier holds another backup than the one named; `413` backup over `MAX_BACKUP_BYTES`; `507` backup cap reached; `500` I/O error. |
| `GET /backup/{key}` | Signed by `key` (the subject is the 32-byte key). `200` octet-stream backup or `404` none or expired. `400` bad key; `401`; `500` I/O error. |

`[courier] url` is the public base URL wallets reach the courier at, in
lowercase `http(s)://host[:port][/path]` form (no userinfo, query, fragment or
default port), and defaults to `http://{addr}`. Signatures cover its origin
(RFC 6454 ASCII: `https://host`) and the target a wallet sends, which is the
URL's path prefix followed by the route. A proxy that strips the prefix
(Caddy's `/courier`, so `url = "https://host/courier"`) leaves the courier
receiving the bare route, so it verifies over the prefix plus the path and query
it received, and over prefix `/list` for the batch route. The URL is never taken
from the request's `Host`. List envelopes use the
network prefix of `da`: `rscsv` for `memory`, `tscsv` otherwise.

`MAX_PROOF_BYTES` is 512 KiB. Defaults are 64 entries per mailbox, 1 GiB
store-wide, and a 7-day TTL, configurable through `[courier] mailbox_cap`,
`store_cap_mb` (MiB), and `ttl_hours`; each entry counts at least 4 KiB against
the store cap. Full mailboxes/stores refuse new entries without evicting
existing ones. An entry's TTL runs from the time it was posted, not from the
later time a post in the same second is listed under; such an entry's file name
carries both (`<listed>-<id>-<posted>.proof`, otherwise `<posted>-<id>.proof`,
as entries stored before were named, which read as they are). Expiry is checked
on mailbox access and by an hourly sweep;
`[courier] data_dir` is required.

A mailbox's contents are encrypted envelopes the courier cannot read
([courier messages](docs/spec.md#courier-messages)); only the holder of the
mailbox key `Q` can list, fetch or delete them, but anyone holding the opening can post, so
posting is unpriced and anyone can fill the store, after which deliveries are
refused (`507`) until entries expire. The courier sees each mailbox's address
and opening, and every client's network origin, so it can link the addresses a
wallet collects. The store's directories are created `0700` and its files
`0600`.

It also keeps one account backup per key, for a wallet's encrypted backup
([wallet](docs/wallet.md#backup-and-restore)). `{key}` is a 64-character hex
x-only public key. An upload is signed over the courier's origin, the digest
of the backup it replaces and that of the new one (`glass_core::backup`), and
replaces the backup held only when `previous` is the SHA-256 digest of that
backup, so a signed upload cannot be replayed once another has replaced it or
at another courier, and of two writers only the one that read the latest wins.
Replacement is atomic (temporary file, sync, rename). A write that fails
before its rename, of a backup or a mailbox entry, removes its temporary file
and counts nothing against either cap; one left behind all the same (a crash,
or a removal that failed too) is dropped, uncounted, by the next sweep or
start. One that fails after the rename (syncing the directory) returns an
error, but the new file is in place and counted as what it is. `MAX_BACKUP_BYTES` is 1
MiB. Backups count against a cap of their own, apart from the mailboxes', so
they cannot crowd deliveries out: 256 MiB by default (`[courier]
backup_cap_mb`), each backup at least 4 KiB. A backup expires a year after its
last upload (`backup_ttl_days`, default 365), checked on access and by the
hourly sweep; an upload over the backup held, even of the same backup, keeps
it another year, and once expired it is as though none was held. Reading one
takes a signature by its key; the courier sees only the key and the
ciphertext.

A payment reaches the mailbox as a `CoinHandoff` (tagged bincode): a
**pending coin** — the payer's prepared sigil, the coin's opening in the sent
coins it commits to, and the publisher's receipt — posted as soon as the
publisher has accepted the sigil, or the whole **coin proof**, posted once the
payer has ratcheted on the sigil. A wallet also posts other
[courier messages](docs/spec.md#courier-messages) (introductions, payment
requests, cancellations, declines and contact updates, carrying cards and requests as
bech32m text) to a contact's mailbox. The wallet opens an entry anonymously or,
on a mailbox kept for a contact, under that contact's card keys, and acts on the
message it holds; it keeps a pending coin only if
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
landed, or a whole proof. Requests, cancellations, declines and contact updates count only
when sealed by a contact under its current card (see docs/wallet.md); posting
needs the address's mailbox opening but no signature, so a mailbox can still be filled
with entries nobody asked for.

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
| `GET /status` | `{ amount, first_amount, balance, providers, issuer, today, campaign, token_keys, places, created_before, welcome_amount, welcome_available, request }`: what a day's token and a first token pay, what the faucet holds (the balance its wallet has saved, read again after every payout and at the end of every background cycle, which publishes, ratchets and pulls its courier, whatever each step returned), the logins it offers (`github`, `x`), the stable name its tokens are issued under (`[faucet] issuer`, defaulting to `[faucet] url`), today (days since the Unix epoch, UTC), the campaign (`{ start, days }`: its first day and how many it runs; `null` with none configured or once it is over), the keys its tokens are signed with (`[{ day, key }]`, a compressed P-384 point in hex: the first tokens' key under day `0`, then one for each day from the campaign's second; empty with no campaign), how many more accounts may enrol today (`null` with no limit or outside the campaign), the date an account must have been made before (`YYYY-MM-DD`, or `null`), and the welcome amount (`null` without a welcome listener). `welcome_available` is true when the listener is enabled and a new welcome fits the remaining unreserved balance, the day's share of `[faucet] welcome_budget` and queue capacity; concurrent claims or welcomes can change it before a request arrives. `request` is the faucet's own payment request for any amount, on its wallet's first address and `[faucet] courier`; the faucet pulls that courier every few seconds, so coins sent to it can be paid out again. Clients ignore fields they do not know, and retry clients hide the welcome action if `welcome_available` is absent. |
| `GET /login/{provider}?tokens={requests}&first={day}` | Starts a login for the wallet's token requests: one `TokenRequest` for the first token, then one for each campaign day after `first`, in order, in hex; `first` is today (UTC), or yesterday in the ten minutes after midnight UTC, for requests made just before it. `303` to the provider's authorization page (authorization-code flow with PKCE; GitHub's with `prompt=select_account`, so a browser signed in there can choose another account), setting the cookie `glass_faucet_state` to the login's `state` for ten minutes (`Secure` when `[faucet] url` is https). `403` when the browser's `Sec-Fetch-Site` is present and neither `same-origin` nor `same-site`: a login starts from the app on the faucet's site. Outside the campaign it goes back to the app at once with `faucet=closed`; requests that are not those of a sign-in on `first`, or a `first` that is neither today nor, in those ten minutes, yesterday, with `faucet=request`. `404` for a provider not configured. No payment request or address is sent. |
| `GET /callback/{provider}?code=&state=` | Where the provider sends the browser back. The `state` must be a login started here, not expired or used, and equal the cookie; the code is exchanged for a token, which reads the account's id and creation date from the provider's user info; the login's token requests are then put on record for the account. Nothing is paid. Always `303` to `[faucet] app` with `faucet=` the outcome: `issued` with `provider=` the login's (the requests are on record, also when the same requests were already; `POST /tokens` answers them), `claimed` (the account is enrolled with another wallet's requests), `young` with `before=` the cutoff (the account was made on or after `[faucet] created_before`; nothing is put on record), `later` (today's places are taken; there are more tomorrow), `full` (every place in the campaign is taken), `closed` (the campaign ended meanwhile), `expired` (also a login dropped for newer ones beyond 10 000 under way), `denied` (the provider reported an error, e.g. the user declined), `request`, or `failed`. |
| `POST /tokens` | Body `{ "tokens": "<token requests>" }`: one request for every key in `token_keys`, in their order. `200 { "start": day, "tokens": "<token responses>" }` when the first token's request and those for the days after some campaign day are a sign-in on record: the day of that sign-in and one `TokenResponse` for the first token and for each day after it, signed with its own key. Repeatable, and needs no sign-in: a restored wallet does not know when it signed in. `404 { "error": "unknown" }` otherwise, and once the campaign is over. |
| `POST /redeem` | Body `{ "token": "<token>", "request": "<payment request>" }`: a claim. Pays `request` `[faucet] first_amount` for an unspent first token on any day of the campaign, or `[faucet] amount` for today's unspent token. `{ "outcome": o }` with status `200` `paid` (the sigil is accepted; the proof follows through the request's courier once it lands), `409` `spent` (redeemed already: paid) or `pending` (another claim holds the token and is still being paid; it spends the token if it pays and releases it if not, so the wallet keeps it), `400` `token` (not this faucet's token, not one for today, or no campaign running) or `request` (another network, a courier other than `[faucet] courier`, or an amount other than the token's), `503` `empty` or `busy` (the last payout did not land within two minutes), `502` `failed` (the network failed before a coin was made, or the token could not be put on record: nothing is paid). Only `paid` spends the token. A claim whose answer is lost to a faucet restart is retried with the same token: `spent` if its coin was made, which the faucet then publishes, and paid as a first try if not. May take up to two minutes while an earlier payout lands, so this route's request timeout is three minutes, not the other routes' one: past it the answer is a `503` with no body, the claim itself runs on to its end, and a retry with the same token is answered `pending` or `spent`, or paid if it was released. |

On `[faucet] welcome_addr` only, a loopback address apart from the public API
above, for the wallet app's server on the same host:

| Route | Returns |
|---|---|
| `POST /welcome` | Body `{ "request": "<payment request>" }`. `202 { "queued": n, "payment_status": s, "payment_coins": [...] }` once the welcome is queued (`n` the queue's length), paid `[faucet] welcome_amount` (default ₿ 5) in a later batch, many payees on one sigil. Acceptance admits the request; publisher preconfirmation follows only after a payout is made and accepted. The background delivery worker uploads its finalised proof after the sigil lands. The faucet defers uploads while preparing or settling payouts and releases its wallet lock for each courier call. Welcomes are keyed by the request's courier mailbox `H_addr(Q, b)`, not its address `b`: a request naming the same `b` under another mailbox key is a different payee. Retries of a queued recipient mailbox return `202` without another queue entry; retries of a mailbox already in persisted sent history return `202 { "queued": 0 }` without another payment, including pending publication or failed delivery and previous login payouts. A retry of a paid mailbox also schedules re-delivery of proofs for its existing transfers, including already Delivered transfers whose courier entries may have expired; it never creates another coin. Proofs are built from the current account state and may differ from the first delivery, but each prepared proof is retained across failures within that recovery request. Re-delivery requests coalesce by mailbox, with at most 1,000 pending mailboxes (`503 full` beyond that). A retry during active recovery does not restart it or resend completed transfers; later payouts to the same mailbox use normal delivery. Successful transfers complete independently; preparation, upload or persistence failures remain queued only until twelve upload rounds or two minutes from the first HTTP upload, whichever comes first. A round counts only when at least one HTTP upload begins; proof preparation, wallet-lock waits, and skipped uploads spend no upload budget. Queued requests do not spend attempts or expire before their first turn. Each recovery schedules retries at least five seconds after its own preceding attempt finishes, independently of worker wake-ups for other mailboxes. Ready recoveries run before the normal backlog; recovery gets a bounded turn starting uploads for at most five seconds per pass, allowing in-flight uploads to finish. Normal delivery yields after five seconds only for a due recovery that is not in preparation-only backoff, and otherwise drains without a turn limit. This readiness decision is made once when the normal turn reaches five seconds and cached for the rest of that turn; a cheap generation check yields to newly admitted requests without rescanning the maps, after any in-flight upload finishes. Preparation-only failures have a separate limit of twelve failed rounds or two minutes from the first actual preparation error; reaching either limit removes the recovery. Wallet-lock waits or skipped turns with no error do not consume either budget. Only already Delivered transfers enter recovery; Pending, Confirmed and DeliveryFailed payouts remain eligible for ordinary delivery regardless of recovery requests. Expiry is checked before each transfer and immediately before its upload, including after waiting for the wallet lock. An upload already in flight may finish after expiry and have its result recorded, but no further uploads start for the expired request. A dedicated worker wakes immediately on a recovery request, releases the wallet lock during courier calls, and otherwise waits five seconds after each completed delivery pass before retrying, without catching up missed timer ticks. Recovery progress is in memory. Submit another `POST /welcome` for the same mailbox if recovery ends without delivery or a restart interrupts it; this retries the existing transfers without another payment. A `202` acknowledges scheduling, not successful delivery. Its additive `payment_status` is the sender's admission state, decided under the queue lock: `new` for a newly queued payment; `pending` for a mailbox already queued, or paid with a sent transfer not yet Delivered (its first delivery is under way); `redelivering` for a paid mailbox whose transfers are all Delivered, now scheduled for proof re-delivery. None establishes receipt or credit by the recipient. The optional `payment_coins` lists all exact sent coin identifiers for this mailbox as sorted, deduplicated 32-byte hex strings. It is captured with admission under the queue lock, includes welcome and login payouts, and is rebuilt from persisted sent history; it does not identify payout purpose or establish recipient credit. An empty list means no coin existed at admission, while omission leaves identities unknown. Sets above 10,000 coins are omitted entirely rather than truncated. The app server forwards validated metadata with `welcome: true`; clients require every exact target to be credited before settling recovery. Older clients ignore the additive field, and older faucets may omit it. No signing, keyfile, consensus or protocol encoding changes. Re-acknowledging an already Delivered transfer neither rewrites the keyfile nor emits another delivery event. Deduplication survives restart with the same faucet wallet; unpaid queues are in memory and must be requested again after restart. `400 { "error": "request" }` for a request the faucet cannot pay (as `/login`'s), `503 { "error": "empty" }` when the faucet holds less than this welcome and every one queued before it (a `202` reserves its coins), `503 { "error": "full" }` with 1,000 queued. |
| `POST /welcome-status` | Body `{ "request": "<payment request>" }`, validated as a welcome request. `200 { "payment_coins": [...] }` reads the same complete exact target set under the welcome lock without admitting a payment, reserving funds, expiring or scheduling recovery, or waiting for the wallet. Empty means no payout has been made; the field is omitted for sets above 10,000 coins. Targets include every payout kind to the request's mailbox and establish neither recipient credit nor payout purpose. The response is `Cache-Control: no-store`. `400 { "error": "request" }` for an invalid request; queue capacity and balance do not gate inspection. |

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
verification: a lookup needs a valid signed payment request, which carries its
mailbox opening, and a solved challenge; anyone holding such a request can then
look up the coins paid to its mailbox. Knowing the address `b` alone is not
enough. The browser still verifies receipt of every returned coin.
A missing endpoint on an older faucet remains unavailable; inspection never
falls back to `/welcome` or schedules proof delivery. This additive read-only
contract changes no signed, keyfile, consensus, or protocol encoding.
