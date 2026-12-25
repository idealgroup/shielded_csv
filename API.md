# HTTP API

One service per config section, each on its own `addr` (defaults: publisher
`:8080`, vRPC `:8090`, archive `:8100`, courier `:8110`, validator `:8120`,
explorer `:8130`, bridge `:8150`, and the own processes of `glass faucet`
`:8140`, which also serves the [names service](#names) under `/names`, and
`glass lightning` `:8160`).
A service closes a connection that takes over 30 s to send the head of a request
(an idle keep-alive connection included), and answers `503` to a request that
takes over 60 s: the services share the node's file descriptors, so connections
that send nothing must not be able to hold them all. Both of the faucet's
listeners do the same, but for its `POST /redeem`, which may wait two minutes
for a payout to land and is answered `503` after three.

Every service, the faucet's included, rate-limits each caller (an address,
an IPv6 address by its `/64`; behind the node's own Caddy the last
`X-Forwarded-For` address) and answers `429` with `Retry-After` when a
request would exceed one of its budgets, before any work is done for it
(`crates/node/src/limit.rs`):

| Budget | Burst | Refilled |
|---|---|---|
| Unsigned reads (`GET`, `HEAD`, `OPTIONS`, the names service's `POST /names/key`) | 400 | 100/s |
| Range and consistency proofs | 20 | 4/s |
| Signed courier reads and deletes | 200 | 30/s |
| Mailboxes in `POST /list` | 512 | 64/s |
| `POST /tx` | 20 | 2/s |
| Other writes (courier posts, backups, bridge, faucet and its sign-ins' `GET`s and `HEAD`s) | 30 | 2/s |
| Bytes stored at the courier (at least 4 KiB a post) | 32 MiB | 32 MiB/hour |
| Posts to one mailbox | 8 | 1 per 5 s |
| Posts to one mailbox, daily | 32 | 32 a day |

A request is charged before it is served, so a refused one has spent its
budgets as far as the one that refused it (a post refused for its mailbox
has spent a write and its bytes), and a request whose budget is spent
waits for its refill, whatever the courier would have answered. A body
without a length (chunked) is charged as the largest its endpoint accepts:
512 KiB for a courier post, 1 MiB and 96 bytes for a backup. `OPTIONS`
counts as an unsigned read, and the `Authorization: Mailbox` header moves
only a `GET` or `DELETE` to signed reads.

A wallet treats a `429` from the publisher as it does `429 backlogged`:
resend later. A courier delivery refused with `429` or `507 mailbox full`
is retried by the wallet's automatic delivery passes after a backoff, 15 s
doubling to an hour. The budgets are per address, so they bound what one
address can do and not what many can. Not limited: processes on the node's
host, whether they reach a service on loopback without `X-Forwarded-For`
(through any local proxy that does not set it, too) or through the public
proxy from the host's own outbound address exactly. A host behind NAT appears as
its NAT's address and is limited.

On a single host, `[faucet] local_delivery = true` sends sealed payment
posts directly to the loopback `[courier] addr`. The courier must be
enabled and its public `url` must exactly match the explicit
`[faucet] courier`. This avoids competing with public wallets for one caller's
write and byte budgets when the faucet would reach its own proxy behind
NAT. Only this host-configured route is direct. The public URL stays in
each signed payment request. Reads, backups and other callers retain their
usual routes and budgets. Storage limits, mailbox capacity and delivery
retry behavior still apply. Leave the setting off (the default) if the
courier runs elsewhere.

The vRPC's and the archive's inclusion, range and consistency proofs are made
off the request-serving threads. Range and consistency proofs are made at
most four at a time across the node: a range from an old root is as long as
the history it spans, and the others wait their turn, so under a flood of them
a request that waits past the 60 s is one of the `503`s. Inclusion proofs take
no turn. Range-snapshot work runs with the ledger lock released, allowing the publisher, scan and sequencing to progress between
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
validator service key the node pins (`[validator] service_key`, required with `url`),
under the node's own network identity; across a mismatch, or for a signature
by any other key, its proofs go out with `None` and nothing is cached. A client uses `attestation` only if it names the service key the client pins and
its signature verifies over exactly the response's root under the client's own network identity, and asks the validator itself if not. A consistency proof
(the history's prefix proof) names no root; it is served bare and checked
between two roots the client already holds. `{nullifier}`, `{anchor}`,
`{from}`, `{to}` and `{root}` are 64-char hex: a nullifier digest (a published
key's `H(0x29 ‖ key)`, or a deposit's `nf_dep`, by which the genesis deposit's
sigil is looked up), or a signed ledger root `H_LEDGER(root ‖ N)` the service
looks up in its own history.

The publisher, vRPC and archive report their node's consensus in `/status` as
`consensus_version`, `max_anchor_age` (`A`), `uniqueness_window` (`B`) and
`sequencing` (`"l1"` or `"validator"`), with `marker`, the DA txid marker the node scans for (hex, as configured;
empty when unset), and `scan_start_height`, the inclusive historical replay
origin or `null` when fresh ledgers start at the live tip. An explicit `0`
replays from DA genesis. Existing ledgers always resume their saved cursor.
The publication baseline reports `consensus_version` **1**. The version
contributes to the network identity and genesis. A wallet requires matching
consensus before publishing, accepting an attested root or using a proof.
The node requires ledger sidecar format 1 and refuses an incompatible
directory with exit status 65.
See [Consensus version](docs/consensus.md#consensus-version).

## Restarts

The mainnet and staging sites put every service behind Caddy
(`deploy/mainnet/site.caddy`, `deploy/staging/site.caddy`). While a
service is down, as during an upgrade, Caddy answers a request for it in
its place, instead of with its own bare `502`, `503` or `504`. On mainnet a
service that already has 300 requests in flight gets the same answer
([Flood protection](deploy/mainnet/README.md#flood-protection)):

| | |
|---|---|
| Status | `503` |
| Headers | `X-Maintenance: restart`, `Retry-After: 60`, `Cache-Control: no-store`, `Access-Control-Allow-Origin: *`, `Access-Control-Expose-Headers: Retry-After, x-maintenance` |
| Body, request whose `Accept` names `text/html` | a short HTML page, "Back in a minute", that reloads itself after 20 s |
| Body, any other request | `{"maintenance":"restart","retry_after":60}` (`application/json`) |

A CORS preflight that meets the restart is allowed (`204`, any method, the
`Authorization` header and any other), as the services' own CORS allows
it, so a page on another origin reads the answer to the request itself.
Only that marker tells the answer apart: a `503` a service gives itself (a
timeout, `503 no-receipt`, a faucet or names refusal with its word) or that
a route answers deliberately (deferred withdrawals) carries none and keeps
its meaning. A request answered so did not reach the service when it was
down, or at its cap, before the request came; one in flight when the service stopped may
have been handled, as with any lost answer, so a client keeps its own
rules for what it resends (a wallet resends a signed transaction only as
[pending state](docs/wallet.md) allows). The browser wallet shows "back in
a minute" for it ([web app: Restarts](web/README.md#restarts)).

## Publisher

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, pending, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, root }`: the queue length, the consensus, the DA marker, the configured replay origin (`null` when unset) and the root (hex) of the ledger sigils are admitted against. A wallet compares the consensus with its own before it signs a sigil for this publisher and refuses a mismatch. It reads `root` only to choose, among roots it holds attested, one the publisher will take when it replaces a stale sigil. |
| `POST /tx` | Submit a wire-encoded `Transaction`; `200` once the sigil is accepted, which makes it certain to be ingested, with the receipt promising so (octet-stream, `Receipt::to_bytes` in `claim::sigil`, told apart by length): the publisher's 64-byte BIP340 signature over the sigil under L1 sequencing (`receipt_message`), the validator's 1,637-byte service signature over `receipt_digest(service_id, d, t)` under validator sequencing ([receipts](docs/consensus.md#receipts)); a validator out of receipt leaves answers `503 no-receipt` and queues nothing — the same sigil again is accepted again, with the same receipt, while it is held and its anchor is still admissible. Accepted means durable only when the node has a `data_dir` (`[archive]`, `[vrpc]` or `[publisher]`); without one the queue and publication log live in memory and a restart forgets them. Refusals start with a code word: `400` malformed/bad proof or signature; `409 in-ledger` this sigil is in a block of the current uniqueness window, checked first, so a sigil that landed is reported so however old its anchor while that window holds its block, or the next block would suppress it as a repeat of a pair it holds; a wallet still confirms it with a publication proof. A different sigil under the same nullifier is admitted beside one held or landed ([publisher admission](docs/consensus.md#publisher-admission)); `422 stale` anchor older than the ledger's last `A` roots, so no block would accept it; `429 backlogged` too many bundles ahead for the anchor to stay admissible (queued sigils and bundles in flight whose anchors have all expired are not counted), or the queue holds `[publisher] max_queue` sigils already (default 10 000) — resend later. `507 persistence-required` an ephemeral validator publisher has exhausted its 8 MiB encoded signed-history budget; this is permanent for that process, so do not retry automatically. The browser remembers the pause across tabs and reopen and offers an explicit retry of the saved pending transaction. Configure a data directory for continued operation; already accepted work and duplicate receipts remain available. A restart of an ephemeral node loses its signed state. `503 behind` the anchor's leaf count is past this publisher's ledger (it may be behind the vRPC the wallet anchored at) — resend later. A sigil whose signature does not verify over the publisher's own root at its anchor count, as one signed over another history, is `400`. A `503` with an empty body is the 60 s request deadline, not a refusal: the outcome is then unknown. Admission that was still waiting for the publisher is cancelled; admission that had begun, or that takes the publisher in the very moment the deadline passes, runs on to its end. Resend the same signed transaction. If it was accepted and is still queued or in flight, the answer is the same receipt; if it has landed since, it is `409 in-ledger`, and the publication proof (`GET /inclusion/{nullifier}/{anchor}` on the vRPC or archive) shows whether the sigil that landed is this one, which is how the wallet tells its own landed sigil from another copy's. It can also be `422 stale` once the uniqueness window no longer holds the block it landed in, so a `422` after an unknown outcome does not show that the first submission failed: check for a matching publication first. The wallet re-signs only once it has proof that the sigil is absent from the `A` blocks after its anchor, which a landed sigil has none of, so it keeps the signed candidate. |

## vRPC

Non-inclusion and inclusion proofs within retention `B'`; same routes for pruned and full shapes.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, tip_height }` |
| `GET /non-inclusion/{nullifier}` | Unspent *now* (the window), under the vRPC's tip root — used by `receive` to obtain the root the validator is asked to attest and the sender's anchor is checked against; `publish` gets the same statement as the last tile of its lifetime range. Wallet `init` creates an account offline. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Tiled lifetime-uniqueness range from the account anchor root `{anchor}` to the tip — fetched by `publish` and `update_ledger_state` with the wallet's own anchor; the response opens the anchor's newest block under that root and ends at the newest leaf of the root it names. With `?max_tiles={n}` (`n ≥ 1`) a range the tip is more than `n` tiles away for ends instead at the ledger right after the block of its `n`-th tile, the root the response names: exactly the `{end}` form's range to that root. A wallet takes its range in such pages (1,023 tiles, about 3 MiB), each from the root the last one ended at ([wallet](docs/wallet.md#client-root-update)). `400` for `max_tiles=0` or a value that is not a count. `404` if the anchor is not in the vRPC's history or an older hop is out of reach (use archive). |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | The same, ending at the root `{end}` and verifying under it: the tiles of an [Exclude](docs/spec.md#2-exclude) step to `{end}`, which a dormant account's catch-up asks for at each intermediate ledger. |
| `GET /inclusion/{nullifier}` | First retained occurrence of the nullifier, for inspection. |
| `GET /inclusion/{nullifier}/{anchor}` | First retained publication strictly after the prepared sigil's anchor. Use `?inclusive=true` for an account-lifetime lookup starting at the anchor's block. The proof opens the accepting block as the newest leaf under its publication root. An earlier occurrence may have been pruned. Check the proof against the requested admissible interval and use the archive when the vRPC lacks the needed occurrence. |
| `GET /landing/{nullifier}/{d}/{t}/{after}` | An `AttestedResponse<LandingResponse>`: where the sigil with list entry `(d, t)` first landed under the nullifier, in a block after the root `{after}` (a payee passes the sigil's anchor), `{d}` 64 hex characters and `{t}` 32 (16 bytes): the published sigil's record, its path in its block's sigil tree, the block as the newest leaf of the root the response names (the one right after it), and `rest`, the segment of the nullifier's entries accepted after it in that block. What a payee completes a pending coin from, and an account ratchets on, with a prefix proof from the excluded anchor ([`docs/shielded-csv-sigil-mac.md`](docs/shielded-csv-sigil-mac.md) §5). Served from the retained blocks, or from the sigil log on a vRPC that keeps one (`FullVrpc`); no window is opened. `400` for a `{t}` of any other length; `404` while it has not landed after `{after}`, or `{after}` is not in the vRPC's history; `410` if a block after `{after}` is no longer retained (use archive). |
| `GET /non-inclusion-range/{nullifier}/{anchor}/deadline` | A `CandidateExpiryResponse`: the expiry evidence of a sigil anchored at `{anchor}` (newest ordinal `a`, last admissible block `D = a + A`), from the window at `m`, the tip while it is at most `a + B` and block `a + B` after that, under the root right after `m`: the window leaf at `m`, the nullifier's list entries in every block of `(a, D]`, the segments of its blocks in `(D, m]`, and the head they link over (empty, or the link of its newest block at or before `a`) ([`docs/shielded-csv-sigil-mac.md`](docs/shielded-csv-sigil-mac.md) §10 item 12). To expire a candidate, authenticate the returned root and verify the response against the sigil's entry `(d, t)`. `404` while the tip is before `D`, or once the service no longer retains the blocks of `(a, m]`, the window at `m`, or the blocks that give the starting link. |
| `GET /consistency-roots/{from}/{to}` | The history tree's prefix proof between two roots — anchors a newer root to a trusted one; `404` if either root is not in the vRPC's history. The proof is fixed-size, two 16-level paths, whatever the gap, and its span is not bounded ([status](docs/status.md)). With `?max_leaves={n}` the caller bounds it: `422` if the roots are more than `n` blocks apart, which a wallet uses where it would reject a longer extension anyway. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications: the latest carrier scanned, so after a DA reorganisation the block that carries the bundle now, and after a copy of the bundle in a later block, that copy. A display location only; confirmation depth is counted from `/publications/{root}` — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. With `?root={root}`, the result locates this nullifier's occurrence in the ledger block at that root: its carrier in the earliest complete indexed block, or, while no complete block is indexed (a reorganisation restored only some of a block's carriers), the latest verified carrier of that sigil under the root. Like the unqualified form it is a display location, not depth evidence. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the earliest DA block, among those still on the chain the node scanned, whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed, the next complete one then taking over. Under validator sequencing, the carried block's ordinal, ordered sigils, root and validator signature must match the node's accepted history. An exact copy of the carriers in a later DA block, which anyone can post, is a valid carrier but never replaces this location: it is what the bridge counts withdrawal depth from, so a copy cannot make a block look younger. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

## Archive

Full history, any gap. Standalone `Archive` or co-located `FullVrpc`.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ consensus_version, uniqueness_window, max_anchor_age, sequencing, marker, scan_start_height, tip_height }` |
| `GET /tip` | An `AttestedResponse<TipResponse>`: `{ root, tip_height }`, the ledger's current root and last ingested DA height, with the validator's signature over the root when the node has it. The same size whatever the history. A wallet whose vRPC is out, ahead of the validator or behind the root the wallet holds asks here for a current root, then for the prefix proof from its own. |
| `GET /inclusion/{nullifier}` | First occurrence of the nullifier over full history, for inspection. Two levels: a path from the leaf to its block's sigil-tree root, then the block's history leaf at its ordinal. A published sigil's leaf is `H_PUBL(H_AUTH(d ‖ t) ‖ publisher ‖ head)`, `d = H_XI(nf ‖ cm(σ) ‖ anchor.root ‖ anchor.n)` and `head` its nullifier's list head after the block; the deposit sigil's is `H_SIGIL(d ‖ 0^32 ‖ 0^32)` ([sigil tree](docs/consensus.md#consensus-state-one-accumulator-block-structured)). Carries the nullifier, account-state commitment, anchor ledger, publisher, tag and head the leaf is recomputed from, so it attests which transition landed, who published it, and in which block. The response's root is the one the ledger had right after that block, of which the block is the newest leaf — the root an account ratcheting on the sigil anchors at — however far the tip has moved since. The vRPC serves the same response within its retained blocks; the archive serves it over any gap. |
| `GET /inclusion/{nullifier}/{anchor}` | First publication strictly after the named root over all archived history. Use `?inclusive=true` to include the anchor's block. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/deadline` | The expiry evidence, with the same verification as for vRPC. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Range non-inclusion from the anchor root, any gap; `?max_tiles={n}` as on the vRPC. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | Range non-inclusion from the anchor root ending at `{end}`, any gap. |
| `GET /window/{nullifier}/{ordinal}/{end}` | An `AttestedResponse<SightingResponse>`: the nullifier's window leaf as of the block at history `{ordinal}`, opened under the root `{end}`, at any block — what a wallet watching its own sigil asks for once its block is older than its vRPC's retention. The same handler as the vRPC's; a window not among the snapshots the archive keeps is rebuilt from its `B` blocks for the request. `404` if `{end}` is not in the history or the block is not under it. |
| `GET /list/{nullifier}/{first}` | An `AttestedResponse<ListResponse>`: the nullifier's list entries in every block from history ordinal `{first}` to the tip, with the tip's window leaf, from any `{first}`. The same handler as the vRPC's; it reads every block from `{first}` to the tip. A wallet watching its own sigil verifies the entries through the block holding the entry it seeks, under that block's window leaf ([`docs/shielded-csv-sigil-mac.md`](docs/shielded-csv-sigil-mac.md) §4). |
| `GET /landing/{nullifier}/{d}/{t}/{after}` | The vRPC's route, by the same handler, from the sigil log over the whole history. `404` while the sigil has not landed after `{after}`. |
| `GET /consistency-roots/{from}/{to}` | The history's prefix proof between two roots, any gap, or at most `?max_leaves={n}` as on the vRPC. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash, number }`: the DA transaction carrying the sigil with this nullifier (`number`: its block's place among the Shielded CSV blocks, 1 the oldest), from the node's index of scanned publications: the latest carrier scanned, so after a DA reorganisation the block that carries the bundle now, and after a copy of the bundle in a later block, that copy. A display location only; confirmation depth is counted from `/publications/{root}` — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed a verified carrier. With `?root={root}`, the result locates this nullifier's occurrence in the ledger block at that root: its carrier in the earliest complete indexed block, or, while no complete block is indexed (a reorganisation restored only some of a block's carriers), the latest verified carrier of that sigil under the root. Like the unqualified form it is a display location, not depth evidence. The memory DA returns synthetic handles rather than Bitcoin transaction IDs. |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the earliest DA block, among those still on the chain the node scanned, whose verified publisher-signed carriers contain the complete canonical ordered sigil set of the ledger block at `{root}`. Partial carriers remain queryable by nullifier but cannot establish whole-block publication, and locations orphaned by a DA reorganisation are removed, the next complete one then taking over. Under validator sequencing, the carried block's ordinal, ordered sigils, root and validator signature must match the node's accepted history. An exact copy of the carriers in a later DA block, which anyone can post, is a valid carrier but never replaces this location: it is what the bridge counts withdrawal depth from, so a copy cannot make a block look younger. `receive` uses this lookup to link a coin only when one transaction carries the complete block. `404` when no complete verified location is indexed, including legacy index entries whose completeness is unknown. |

## Validator

Root attestation, and the only service that holds the root-signing key. It
reads the ledger of the node it runs in.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ validator }`: the validator's service key (hex, 49 bytes), which clients pin root attestations to (`[validator] service_key`; the wallet's `--validator`). A wallet reads it only to tell a validator with another key from one that is behind. |
| `GET /root/{root}` | `RootAttestation { signed, consensus, marker }`: the `SignedRoot { root, validator, signature }` over exactly `{root}` (`validator` the 49-byte service key, `signature` its height-32 XMSS signature, 1,637 bytes), if this node's ledger has had it: its tip or any earlier root, with the ledger's `Consensus` and DA marker. `404` otherwise: the validator is behind the node that served the proof, or that node's root is not the ledger's. A signature states that the root was in the validator's history, not that it is the tip. It is over the root together with the ledger's network identity (`H(0x2d ‖ network ‖ root)`, see [network identity](docs/consensus.md#network-identity)), so it verifies only for a client configured with that network's consensus settings, DA marker and publisher key (under validator sequencing the validator's service key, which is the publisher there). `consensus` and `marker` are unsigned labels: a wallet compares the consensus first, to report a mismatch as one, and then verifies the signature under its own identity; a node relaying signatures from `[validator] url` relays none made under another consensus, marker or network identity than its own, or by another key than the `[validator] service_key` it pins. A wallet takes the signature only if `validator` is exactly the service key it pins and the signature verifies (`SignedRoot::attested`). |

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
| `GET /status` | `{ marker, scanned_height, shielded_blocks, publisher, sequencing, publication }`: the DA txid marker publications carry, the last DA height scanned (`null` only until the node has scanned or seeded a block, as on a memory DA that has none yet), how many blocks `/blocks` lists in all, whether `/pending` has a publisher behind it, and the sequencing mode (`"l1"` or `"validator"`). `publication` is `null` except on the validator's own node under validator sequencing, where it is `{ newest, open, oldest_open }`, read in one consistent read of the validator's record: the newest ordinal `/blocks` lists (`0` when none), how many listed blocks are not `"l1_confirmed"` (by the rule `/blocks` uses for `state`), and the lowest-ordinal of those as `{ ordinal, state }`, `state` `"sequenced"` or `"posted"`, or `null` when none is open. |
| `GET /blocks?before={number}&limit={n}` | The blocks, newest first, numbered below `before` when given, at most `limit` (default 20, at most 100). Under L1 sequencing the shape is `[{ number, height, block_hash, root, complete, median_time?, txs: [{ txid, nullifiers }] }]`: DA blocks that carried accepted publications, with `complete` true only when the listed carriers include the complete canonical block, `median_time` the DA block's median time past in Unix seconds on a backend that dates its blocks (Bitcoin; what a bridge's [closing point](#bridge) is placed by), `number` the block's place among all the blocks listed, 1 the oldest. A bundle a later block carried again (a reorganisation re-landing it, or a copy) is listed only there. A DA block is listed once per ledger root its bundles were accepted under (a block that re-landed bundles after a reorganisation has more than one), so pages go by `number`, not `height`. Under validator sequencing `complete` is absent: these are the ledger's blocks, `number` the block's ordinal, each with `nullifiers` (its sigils', there before any transaction carries them) and `state`: `"sequenced"` (signed, in no batch yet: `height` and `block_hash` are `null`, `txs` empty), `"posted"` (its batch was sent and no scanned block holds it: `txs` names the transactions sent, `height` is `null`) or `"l1_confirmed"` (its batch landed in the DA block `height`, with `confirmations`, how many DA blocks the node has scanned since, 1 for the block itself). Until the batch lands the validator is the only source of a block, so `sequenced` and `posted` rest on its word alone. |
| `GET /block/{ordinal}` | Under validator sequencing, one ledger block as the validator signed it, whether or not a batch carries it yet: `{ kind: "block", state, ordinal, count, sigils: [{ nullifier, commitment, anchor, signature }], root, signature, txids, bytes }`, hex throughout (a sigil's `anchor` is its anchor's leaf count as its 8 little-endian wire bytes), `signature` the validator's (the validator is the block's publisher, so the block has no publisher field), `bytes` the block's encoded length inside a batch (without the batch's 40-byte header: its 8-byte first ordinal and 32-byte aggregate response), `txids` the transactions carrying its batch, if any. `404` for an ordinal the validator has not sequenced, or under L1 sequencing. |
| `GET /pending` | `{ queued, queued_count, landed, in_flight, additional_in_flight, in_flight_count }`: the first 100 nullifiers the publisher accepted, each with a receipt, and has not bundled yet, and how many it holds in all (`queued_count`, at most `[publisher] max_queue`); a queued sigil whose anchor expires is dropped with the block that expires it, so the queue lists only what can still land; `landed`, a map from a nullifier a bundle lists as `expired` to where its replacement landed, in the shape of a `/publication/{nullifier}` answer: the carrier, where it lands now, of the first sigil under the nullifier that a ledger block at or after the newest expired anchor listed for it accepted, by ledger ordinal, not DA height (an earlier use of the key, which consensus allows again after `B` blocks, is left out, even carried again later; found from the publication index, so a replacement that has left the uniqueness window is still found while the index holds its carrier. If a reorganisation removes that carrier, the key is omitted from `landed` until a carrier of the same acceptance is available again); and the oldest signed L1 bundle awaiting ingestion, `{ id, txids, nullifiers, expired }` (`id` the digest of the bundle's signed bytes, hex, which tells listed bundles apart: two can hold the same nullifier; `txids` empty until broadcast; `expired` those of `nullifiers` whose sigils' anchors have expired, which the bundle still carries but consensus will refuse, so they are not pending and a replacement under the same nullifier may be queued, in flight or landed), or `null`. `additional_in_flight` lists the next bundles in publication order with the same fields, so that at most 8 bundles are listed in all; `in_flight_count` is how many await ingestion, listed or not. The explorer page’s pending total is `queued_count` plus the sigils in the listed bundles that are not `expired`: exact unless bundles are left out, and then shown as a lower bound. It shows a wallet key as preconfirmed or in the mempool only while a sigil under it can still land, and as expired when the lists name it only as expired and are complete; while they are cut short its replacement may be among what is left out, and it is shown as not located yet. While either count exceeds what is listed, and before `/pending` has first answered, the page asks `/publication/{nullifier}` for none of the wallet’s keys, since a key missing from the lists may still be pending. It never asks for a key the lists name, expired or not, broadcast or not: the publisher holding it is public, and the request would only tell the server whose key it is. An expired key's replacement is found from `landed` instead, and the page reads that publication's `/bundle/{txid}` only when the reader opens the row, not for the row a wallet link opens by itself: a bundle of one sigil would name the key by its transaction. Under validator sequencing the list is empty, the count 0 and `in_flight` always `null`: a batch in flight carries blocks `/blocks` lists as `posted`, and `queued` holds what is not sequenced yet. Validator mode reads at most 100 queue entries and the queue count, without loading historical batch bodies, including orphaned batches after a rebuild. |
| `GET /bundle/{txid}` | The publication a DA transaction carried, decoded. A bundle: `{ kind: "bundle", carrier, framing, publisher, signature, response, groups: [{ anchor, count, sigils: [{ nullifier, pubkey, commitment, anchor, nonce, tag }] }], bytes }`; `response` its one BIP 458 aggregate, a group's and a sigil's `anchor` the anchor's leaf count as its 8 little-endian wire bytes; a batch: `{ kind: "batch", carrier, framing, count, response, blocks: [{ ordinal, groups, root, signature }], bytes }`, `response` the batch's one BIP 458 aggregate over every sigil of every block in order, each block's `groups` as a bundle's (a block's body is its groups alone, with no publisher key, signature or response of its own), `root` the ledger root after it, and `signature` the validator's over the block (its network identity, ordinal, body and root; see [batches](docs/protocol.md#batches)), the only signature over a block: under validator sequencing the validator is the publisher. The node reads a payload as a bundle under L1 sequencing and as a batch under validator sequencing. Hex throughout. `carrier` is `"annex"` or `"witness"` and `framing` the parts around the bundle in transaction order, each `{ kind, … }`: for an annex `annex_prefix` and `annex_tag` (`hex`); for a commit-reveal reveal `signature`, `key`, `op` (`name`: `OP_CHECKSIG`, `OP_FALSE`, `OP_IF`), `envelope_tag`, one `data` per push (`offset`, `bytes`), `op` `OP_ENDIF`, `control_block`. `bytes` is the annex's length, or the leaf script's. On the Mutinynet DA the node fetches the transaction and reads it as its scanner does, so carrier and bytes are what was mined, whoever published it and whatever `da_publish` is; `404` for a transaction without our txid marker or publication, `502` if the DA backend cannot be read. `429` once the node's backend lookup budget is spent (below). On the memory DA, which has no transactions, `{txid}` is the id the index gives a publication there, the height of the block that carried it, and the payload is read from the in-memory chain and shown as an annex (`404` for a block without exactly one payload). |
| `GET /publication/{nullifier}`, `GET /publications/{root}` | As on the [vRPC](#vrpc). Under validator sequencing a sigil is indexed once the batch carrying its block is scanned, under the root its block made. Every block is confirmed by the body digest its history opening keeps (`SigilRecord::block_digest` of its records), so a pruned node indexes any block whatever its retention: under validator sequencing a catch-up batch larger than retention, on the validator's own node the blocks it sequenced before their batch landed, a later copy, and the same batch scanned again after a reorganisation or a crash. A carried block copy with a sigil removed, added, reordered or changed is not confirmed; one differing only in a sigil's nonce is. Under L1 sequencing a copy with a sigil removed, reordered, changed or attributed to another publisher is not complete, nor, once the block is past retention, one with a sigil the block did not accept added. |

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

For a publication read from a Bitcoin transaction, `/bundle/{txid}` includes
`witness_hex`, the full hex of the input-0 witness item carrying the publication,
and `witness_index`, its zero-based index in that input's witness stack.
For a reveal transaction this is the leaf script, the second witness item in
a reveal built by the Glass publisher. Use `witness_index` to locate the script
when another publisher supplies a different witness stack.
Each `data` framing entry's `offset` counts bytes from the start of that script
to the first byte after the push opcode and its length prefix. Its `bytes`
counts the payload bytes in the push. For an annex, `witness_hex` is the last
witness item, including the two framing bytes at the start. The memory DA and
a sequenced block served by `/block/{ordinal}` have no Bitcoin witness item.

Inside the payload each published sigil occupies 112 bytes in the order
`pubkey` (32), `commitment` (32), `nonce` (32), `tag` (16). The lookup
`nullifier` is derived from the x-only `pubkey`. A client can match this
digest against its wallet history and use the push offsets to highlight the
record in the witness even when a script push splits it.

On a Bitcoin DA `/bundle/{txid}` reads the transaction through the backend client
the scanner also depends on, and anyone can ask for any 64-hex string with the
marker. On a `bitcoind` backend it asks for a transaction the publication index holds
in each block the scan found it in, then in the mempool: a node without `txindex`, as
on mainnet, finds a confirmed transaction only in its block, so there one the scan has
not indexed is found only while pending. The node therefore remembers its answers (a publication for 5 minutes, in a cache
bounded by entries and by the bytes they hold, including the payload, framing
and witness hex; an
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
pending coin's receipt is the network's receipt key's; a completed coin's
time must be a root the node's own ledger has had. The bridge proves nothing:
it decides the coin's prepare proof with its prover and checks the paths and
publication natively (`SentCoin::check`), the check a wallet runs before
proving Receive. It answers with its
**acknowledgement**, a BIP340 signature over `H(0x10 ‖ bridge ‖ key)`, where
`key` is the coin's **withdrawal key**, `H(0x0f ‖ seed ‖ recipient ‖
amount_le)`: a hash of the whole leaf, so one coin is paid once however it is
handed over, and no other coin can take its place. A settlement pass every few
seconds completes each pending claim's coin from the node's own publication
proof once the sigil is in its ledger, and once the DA block carrying the
sigil's block has `[bridge] depth` confirmations (read from the publication
index, so under validator sequencing once the batch landed) records the on-chain
payout. Every record is appended to
`withdrawals.jsonl` under `[bridge] data_dir` and synced before it takes effect.
Startup truncates only an unterminated final record. Corrupt complete records
still fail startup, as does a stored claim whose handoff the bridge's prover
does not verify under the ledger's window: a log is bound to the verifier that
admitted its claims, and no record is dropped, so payout recovery and
duplicate-payment protection are kept. No Lightning payment is sent for a claim
the prover rejects.

**Withdrawal window.** `[bridge] opens` and `closes`, each optional and a
`YYYY-MM-DD` date in UTC, bound the days new withdrawals are taken: from 00:00
UTC on `opens` to the end of `closes`, inclusive. A node with a bound that is
not such a date, or with `closes` before `opens`, refuses to start. Outside the
window the bridge issues no new batch of withdrawal tokens and answers
`POST /tokens/check` with `422`; a batch its gate has on record is still
signed again, so a restored wallet gets back the tokens for coins it made in
time, whose claims (with a token, to `POST /gated-claims`) are judged as
below, not by the window. Before the first day it refuses a claim for a coin it holds no
claim for (`422`, "withdrawals open on 2026-12-25 (UTC)"); the wallet keeps
such a claim and hands it over again until it is admitted.

After the close a claim is judged by where its coin was published, not by
when the claim arrives. Six hours after the end of the last day
(`CLAIM_GRACE_SECS`) is the **deadline**. Until then a claim for a new coin is
admitted as within the window, held to nothing. From then on a claim for a
coin the bridge holds no claim for is judged against it, however late the
claim comes, by the coin's publication: for a completed proof, the ledger
block its time names (verified with the claim, and a root this ledger has
had); for a pending coin, only the block this ledger accepted its own signed
sigil in, within its anchor's admissible blocks.

On a DA backend that dates its blocks (the Bitcoin one: each scanned block's
median time past, esplora's `mediantime` or bitcoind's `getblockheader`), a
coin counts if the DA block carrying its publication on the current chain has
a median time past before the deadline: the earliest Bitcoin block, on the
branch the node's scan follows now, that carries that ledger block complete
(and, for a pending coin, its sigil). Median time past is the median of a
block's own and its ten predecessors' header times, so it trails the wall
clock, by about an hour on mainnet: a block mined up to roughly an hour after
the deadline still counts, and the effective boundary is that much later than
the deadline itself. Each claim is judged by its own carrier, read anew from
the publication index each time: after a reorganisation by where the
replacement branch carries it, whatever ordinal the ledger gives it there,
and under validator sequencing each block by its own carrier, whatever order
the validator's blocks reached the DA chain in (a block held back for a
missing predecessor counts by the block it was replayed from; one the
validator appended itself only once its batch is scanned). The index keeps
each block's median time past, so the judgement survives a restart. An entry
written without one (by an older node) is dated from that block's header by
a task beside the scan, never on its path, so a slow historical lookup holds
up neither ledger ingestion nor the close; each block on its own, with a
timeout, so one the backend cannot serve now is tried again later without
holding up the rest. The dates are kept in `publication-dates.jsonl` beside
the index, which an older binary rolled back to ignores; a date or index line
whose write fails partway is cut off before the next one is written. A coin is never admitted by an undated carrier. A
claim held to a deadline keeps it if `closes` is later moved or removed: its
replacements are judged by that deadline and the close resolved for it. On the in-memory backend, which dates no blocks (tests and
local demos), a coin counts if its ledger block is at or before the ledger's
newest block when the close is resolved (below): blocks accepted before a late
resolution count too.

The bridge judges claims after the deadline only once it has resolved the
close: once the ledger is known to hold every block the DA chain carried by
the deadline. The node's scan marks the time at which it last read the DA
chain to its tip with nothing it read held back (under validator sequencing,
no block waiting for a missing predecessor, the network's first validator
block included, and no replay of such a block under way). Reaching the tip a
DA backend reports only says the ledger has what that backend has, and a
lagging replica reports a valid prefix of the chain, so on a backend that
dates its blocks the scan must also have been caught up holding a block whose
median time past is the deadline or later: a replica stuck before the
deadline cannot show one. Both marks belong to the branch the scan follows: a
DA reorganisation forgets them above its fork point, so the replacement branch
must show its own, and the bridge reads them under the scan's rewind guard.
After a restart the scan dates the block at its saved cursor again, by its
header alone (waiting at most 20 seconds for it, and trying again at its next
look), so a node already
at the tip resolves without waiting for another block. So a scan that
lags, a backend that lags, a reorganisation not yet rescanned, a held-back
block, or a DA backend out of reach puts it off. The settler looks every few
seconds, and a claim or `GET /status` looks too. The resolution (with the
ledger point on the in-memory backend) is logged in the claim log the first
time and never moved, restarts included.

While the deadline has passed and the close is not yet resolved, a claim for a
coin the bridge holds no claim for is neither admitted nor refused: `503`,
"withdrawals closed on 2026-12-31 (UTC): this bridge cannot yet tell which
coins were published by the close; claim again later". So is one whose
publication's DA block is not indexed on the current branch, or is but not
yet dated (`503`, "… this bridge cannot yet tell when this coin was published;
claim again later"). The wallet keeps such a claim unclaimed and makes it
again with each check of its withdrawals, as after any failed claim. A coin
published after the deadline is refused (`422`, "withdrawals closed on
2026-12-31 (UTC): this coin was not published by the close"); a pending coin
whose sigil this ledger does not hold is refused too, but as not found yet
("… this coin's publication is not on this ledger yet; claim it again once it
is, or with its completed proof"), which the wallet's retries meet. A claim
first admitted after the deadline keeps the deadline in the claim log, and
every replacement of it (a later pending handoff, a completed proof) is judged
against it again, by its own publication. So a coin made before the close,
which the wallet and the web app spend into its withdrawal commitment before
the claim is made, stays claimable after any outage of the wallet or the
bridge, as long as its sigil landed within six hours of the close (by median
time past, on Bitcoin). The bound runs the other way too: a coin made after the
close by a wallet that ignores the window is admitted if its sigil lands within
those six hours. The wallet
and the web app make no coin after the close.

A repeat of a claim the bridge acknowledged (the same bytes, still
`acknowledged`), and any claim for a coin whose payout is recorded, is
answered from the claim log without being judged again, so its retries are
answered after its evidence has aged out of the ledger's retained blocks; only
a replacement is judged again. A repeat of a claim that expired or was
rejected is refused as before (`422`) and may be replaced.

The window, like the policy and the gate, governs admission only: a claim
admitted is still settled and paid after the close, its retries and
replacements are taken, and its record is served. The [Lightning payout
service](#lightning-payout-service) reads the same two keys from the shared
config and keeps the same window, judged at the time it took each coin in. A
wallet reads the window from `/status` and makes no coin outside it, by its
own clock; the bridge decides by its own clock and its own ledger.

| Route | Returns |
|---|---|
| `GET /health` | `200 OK`; `503` after a claim-log write failure, with restart required. |
| `GET /status` | `{ bridge, lightning, receipt_key, depth, scripts, min_value, fees, max_value?, gate?, opens?, closes?, closed_at?, claims, payouts_recorded, payouts, address? }`: the bridge's x-only key (hex), the [Lightning payout service](#lightning-payout-service)'s URL (`[bridge] lightning`, else `http://<[lightning] addr>`; a bridge with neither, or with a URL that is not an `http` or `https` base URL with a host a browser's URL parser accepts (WHATWG URL rules, so not `http://[1:2]` or `http://256.0.0.1`), no query or fragment and at most 2048 bytes, refuses to start, and a wallet reads such a status as naming no payout service), the receipt key it checks pending coins against, the depth `D`, the script types it pays (`p2wpkh`, `p2wsh`, `p2tr`, `p2pkh`, `p2sh`), its minimum and, when there is one, its ceiling for one withdrawal in satoshis (the minimum is at least what a payout to any of those script types needs, the 1 sat/vB fee plus the script's dust limit: a node configured with less refuses to start), `fees`, an object from each of those script type names to the size fee in satoshis of a payout to that type with one input and no change, so a wallet can show the fee before the coin is made, its [post gate](#post-gate) `{ issuer, epoch, key, tokens, require, signin? }` when it has one (`signin`, present when tokens need a [sign-in](#sign-in), is `{ issuer, post }`: the sign-in service's URL, and whether an X account must make the post too; a GitHub account never does), the [withdrawal window](#bridge)'s first and last days (`YYYY-MM-DD`, UTC) when they are set and, on the in-memory backend, its closing ledger point (`closed_at`, a ledger block ordinal) once the close is resolved, and counts of all claims (`claims`) and recorded on-chain payouts (`payouts_recorded`). `payouts` is `"recorded"`, or `"broadcast"` with the `address` payouts are made from. |
| `POST /claims` | Octet-stream body: the claim. `201` acknowledged or `200` already held (a repeat of an acknowledged claim, or any claim for a recorded payout, returning the stored acknowledgement and outcome without judging it again, another write or a payout; a repeat of an expired or rejected claim is refused with `422`), JSON `{ key, acknowledgement, new, state, payout?, reason? }` (`state` one of `acknowledged`, `payout_recorded`, `expired`, `rejected`; hex throughout; `reason` on an `acknowledged` claim is what it waits for when that is not its sigil landing with depth, see below). `400` not a claim; `422` refused, with the reason as text: the handoff does not verify, the opening is not of the coin's recipient, the script or value fails the policy, or the value is below the payout's own fee plus the script's dust limit so that no transaction could pay it, and the bridge holds no claim for the coin (a key it already holds was admitted under an earlier policy and is not refused under a later one), the receipt is not the network's, a pending coin's sigil anchor is not one this node's ledger has had (a ledger behind the wallet's has it later), the completed coin's time is unknown here, or the attempt cannot replace the held claim; and, for a coin the bridge holds no claim for, a claim before the withdrawal window opens, or after its deadline for a coin not published by it (or a pending coin whose publication is not found yet), and the same deadline for the replacements of a claim first admitted after it. `503` for a coin the bridge holds no claim for, after the deadline while the close is not resolved or the coin's publication is not yet dated here: whether it was published by the deadline cannot be told yet, so it is neither admitted nor refused, to be claimed again. `500` the claim could not be durably logged. |
| `POST /gated-claims` | Octet-stream body: a withdrawal token (the RFC 9578 `Token`, 146 bytes) and then the claim. Answers as `POST /claims`. On a bridge with a [post gate](#post-gate), a coin it holds no claim for is admitted only here, and the token is spent in the claim's own log record; `403` with JSON `{ "error": word, "reason": text }` when the token is not this epoch's (`token_invalid`) or is spent (`token_spent`), and on `POST /claims` when a new coin comes with none (`token_required`): a status of its own, so a wallet knows the claim may be made again with another token, and a word, since a proxy, CDN or firewall in front of the bridge answers `403` too, which says nothing of the token. A wallet takes only a `403` with one of these words for a refusal of its token; any other `403` is an ordinary failure, after which the claim is made again with the token it has (see [refusals for the token](#refusals-for-the-token)). A held coin's retry or replacement needs no token, and one sent with it is not spent. On an ungated bridge the token is ignored. |
| `POST /tokens` | JSON `{ post?, pass?, secret, requests }`: the address of a post on X, the [sign-in pass](#sign-in), the post secret (hex, 32 bytes) and the token requests (hex, exactly the gate's `tokens` of them). `post` is needed on a gate without sign-in, and with it for a pass of an X account while `signin.post` is true; `pass` on a gate with sign-in; each is ignored where it is not needed. `200` `{ responses }` (hex, one `TokenResponse` per request). `400` not a post address or malformed requests; `422` with the reason as text: no public post there, the post lacks the secret's code or a required text, or the account's tokens went to another wallet's requests, or the day is outside the withdrawal window and the requests are not the account's batch on record (requests no account has on record are refused before the post is looked up; the account's own are signed again, as at any time, so a restored wallet recovers its tokens after the close); `422`, or `400` for `pass_malformed`, with `word: reason` as text when the pass or its account is refused, the word one of [these](#refusals-for-the-account); `503` the post could not be looked up or the issuance judged or recorded; `429` the caller has had its share of new lookups for now (see [post gate](#post-gate)); `404` on a bridge with no gate. |
| `POST /tokens/check` | Octet-stream body: a withdrawal token. `204` if it would admit a coin the bridge holds no claim for as things stand, and always on a bridge with no gate; `403` with `{ "error", "reason" }` as on `POST /gated-claims` (`token_invalid`, `token_spent`) when it is not this epoch's or is spent; `422` outside the withdrawal window, when no token would admit a new coin, a recovered one included: the claim of a coin made in time is not checked here but sent with its token, and judged by its publication. Nothing is reserved: of two wallets told yes for one token, the second to claim is refused. A wallet asks before it makes a coin, since a coin made with a token the bridge will not take is spent all the same. |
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
([wallet](docs/wallet.md#withdrawals)).

The bridge keeps the coin's ledger anchor and DA height in the claim log.
The withdrawal key appears in the public payout list and the transaction's
`OP_RETURN`, so revealing the ledger location would link the payout to one
ledger block.

The bridge store uses format 1. Each claim carries
a coin with its window-bound prepare proof and an on-chain opening. When a
pending coin settles, the bridge also keeps the completed coin. It logs when
the withdrawal window's close was resolved and the deadline for each claim
first admitted after the close. On every open and before
paying, the bridge re-decides each stored claim with its prover under its
consensus window, and for a settled pending coin the completed coin that
authorised the payout too. A log with any claim its prover does not
decide, or whose claims or completed coins do not decode under its proof
encoding, stops the
node with exit status 78 (`EX_CONFIG`). That has two causes the node cannot
tell apart: the log was written under another verifier (a different proof
system, encoding or consensus window), or its claim bytes were corrupted under
this one. Either way a single such record prevents startup, including a claim
proved under a window other than the ledger's, and no ledger rebuild changes
that: an operator restores the log or runs the verifier that wrote it. The node refuses
a store of another format with status 65, even if empty. Start a new
network with a fresh data directory and keep the previous store intact.

### Post gate

With `[bridge.gate] issuer` set a coin the bridge holds no claim for needs a
**withdrawal token**, and a public post on X earns a batch of them
(`crates/node/src/gate.rs`), or, with a sign-in service configured, a
[sign-in](#sign-in) does. A post alone is there for publicity. It is not a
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
which is how a restored wallet gets its tokens back, also outside the
withdrawal window, where no new batch is issued.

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
**Lightning.** `POST /tokens/spend` lets the [Lightning payout
service](#lightning-payout-service) spend the same tokens, so one token buys
one withdrawal whichever way it is paid. **It is internal**: it exists only
with a spend key set (`[bridge.gate] spend_key_file`, or
`GLASS_BRIDGE_SPEND_KEY`: at least 32 visible ASCII characters, shared with
that service), and no public proxy should route it. The request carries
`Authorization: Bearer <spend key>` and JSON `{ token, withdrawal }`, both hex:
the token (146 bytes) and the Lightning withdrawal's id (16 bytes).

| Answer | Meaning |
|---|---|
| `204` | The token is spent for that withdrawal, by this request or an earlier one: asking again after a lost answer is safe. |
| `403` `{ "error": "token_spent", "reason" }` | Spent for another withdrawal, or by an on-chain claim. |
| `403` `{ "error": "token_invalid", "reason" }` | Not a token of this gate's epoch. |
| `401` | No spend key, or the wrong one. |
| `400` | The body is not a token and a withdrawal. |
| `500` | The spend could not be written. The bridge admits no new claim or spend until it is restarted, as after a claim it could not write. |

Such spends are kept in `token-spends.jsonl` beside the claim log, one line of
nonce and withdrawal each, synced before the answer, and `POST /tokens/check`
and `POST /gated-claims` refuse a token in it as `token_spent`. Keep it with
the claim log: without it, or under a bridge too old to read it, those tokens
could be spent again on-chain. The withdrawal window is not judged here: the
service judges a coin by when it took it.

Spent token nonces are kept in `withdrawals.jsonl`, in the `claimed` record
that admitted the coin, so no failure can spend a token without a claim or
admit a claim without one. Deleting `gate.key` and `gate.json` when an epoch
is over leaves nothing that can be tested against a handle. A different
`epoch` sets the old record aside. With sign-in or a rate limit there are
[more files](#review-and-the-rate-brake), to be deleted with them.

#### Sign-in

With `[bridge.gate.signin]` `issuer` and `key` set, `POST /tokens` needs a
**sign-in pass**: a sign-in service's signed word that the wallet's owner
signed in with an X or GitHub account. The service checks the sign-in and
applies its own account rules; the bridge checks only the pass. So the gate
is as good as the service's checks and the secrecy of its key, no better, and
all of this is unaudited software for test funds only.

A pass is `hex(σ ‖ body)`: a 64-byte BIP340 signature by `key` (x-only, 32
bytes) over the tagged hash `SHA256(SHA256(tag) ‖ SHA256(tag) ‖ body)`, `tag`
the string `scsv/withdrawal-pass`, and then the body, at most 4096 bytes of
UTF-8 JSON, an object with exactly these fields (`crates/node/src/pass.rs`,
which signs and verifies it and has a fixed test vector):

| Field | |
| --- | --- |
| `issuer` | The sign-in service's URL, equal to `[bridge.gate.signin] issuer`. |
| `audience` | The gate's `issuer`. |
| `epoch` | The gate's `epoch`. |
| `provider` | `"x"` or `"github"`. |
| `account` | 32 bytes as 64 lower-case hex digits: a hash of the provider and the account's permanent ID under a key only the service has, the same at every sign-in. |
| `handle` | The account's handle or login, lower case: 1 to 39 of `a-z0-9_-`. |
| `code` | The wallet's post code, which binds the pass to the wallet with its secret. |
| `expires` | Unix seconds; the pass is refused from then on. About ten minutes after the sign-in. |
| `hold` | The names of the service's rules that flagged the account, at most 16, each 1 to 32 of `a-z0-9_-`; `[]` when none did. |

The signature is checked over the body's bytes as received, before they are
parsed. The batch is filed in `gate.json` under `account` instead of a handle
hash: one account has one batch per epoch, and the same requests are signed
again whenever they come with a valid pass. An X account must still make the
post, whose author must be `handle`, unless `[bridge.gate] post = false`; a
GitHub account makes none, and its pass alone earns the tokens. An epoch run
without sign-in has its record by handle and not by account, so turning
sign-in on or off within an epoch lets an account that has its batch earn
another: start a new `epoch` with it.

#### Review and the rate brake

An account whose pass has a non-empty `hold` is issued nothing: it is listed
for the operator and answered `account_held` until released. A batch already
on record is signed again whatever the pass says.

`[bridge.gate] max_per_10_minutes` and `max_per_hour` cap the new batches
issued over all accounts, on a gate with or without sign-in. The batch that
would be one more trips the brake, which stays tripped over restarts: every
account that would be issued a new batch is held instead, under the rule
`rate`. Batches of released accounts do not count, so releasing many does not
trip it. The operator, on the bridge's host, as its user and while it runs:

```sh
glass node --config glass_coins.toml gate held [--all]
glass node --config glass_coins.toml gate release <account>...
glass node --config glass_coins.toml gate reject <account>...
glass node --config glass_coins.toml gate resume
```

`held` prints one tab-separated line for each account not yet decided (all of
them with `--all`): account, provider, handle, rules, when it was first held
(Unix seconds), the SHA-256 of its requests, and the decision. A released
account is issued its batch the next time it asks with a valid pass, flagged
or not and brake or not; a rejected one is refused, its batch on record
included, for the rest of the epoch or until released. `resume` lets the
brake go and starts its count afresh; accounts held meanwhile stay held until
released.

Three more files are kept beside `gate.json` (`crates/node/src/gate_review.rs`):
`gate-held.json` (the held accounts, **with their handles in clear**) and
`gate-brake.json` (the times of the last hour's batches and the number of
trips), written by the bridge, and `gate-decisions.json`, written by the
commands and read by the bridge at each decision. If it cannot be read,
nothing is issued (`503`).

#### Refusals for the account

`POST /tokens` answers these as text, `word: reason`: the word is fixed, the
reason a line for people. Its other refusals are a reason alone.

| Word | Status | |
| --- | --- | --- |
| `pass_required` | `422` | The gate has a sign-in service and no pass came: sign in. |
| `pass_malformed` | `400` | Not a pass, or a field outside its limits. |
| `pass_expired` | `422` | Sign in again. |
| `pass_invalid` | `422` | Not signed by the service's key, or for another service, bridge, epoch or wallet; the reason says which. |
| `author_mismatch` | `422` | The post is not by the account that signed in. |
| `account_held` | `422` | Held for the operator's review: try again later. |
| `account_rejected` | `422` | The operator refused the account. |

### Refusals for the token

The bridge refuses a claim or a token check for its token with `403` and
`{ "error": word, "reason": text }`: `token_required` (a new coin with no
token), `token_invalid` (not a token of this gate's epoch) or `token_spent`
(another coin's claim took it), `reason` a line for people. Its other
refusals are text, under other statuses. A wallet passes a token over as
spent only for one of these words: a `403` that a reverse proxy, CDN or web
application firewall answers in front of the bridge (a blocked request, a
bot challenge) is an ordinary failure, so a token check answered so makes no
coin and uses no token, and a claim answered so stays to be claimed again
with the token it was made with. Taking that `403` for the bridge's word
would pass over every token tried, and give a withdrawal made with one the
others too, for good, while the bridge still held them all unspent.

The word was added with no version or format number: the HTTP API has
none, and neither the bridge's claim log (format 1) nor the wallet's keyfile
holds the answer. Across versions:

- An older wallet at a newer bridge takes any `403` for the token's refusal,
  as before, and still passes over a spent token. Where it shows the
  bridge's reason (the CLI's message, a withdrawal's claim error) it shows
  the JSON body, `{"error":"token_spent","reason":"this withdrawal token has
  been spent"}`, where it showed the sentence; the browser app passes such a
  token over without showing it.
- A newer wallet at an older bridge, whose `403` is text, takes no `403` for
  the token's refusal: a check refused for a spent token is a failure with
  nothing made, and a claim refused so stays waiting with its token, asking
  for no other, until the bridge is updated. That is the safe direction: no
  token is given up that the bridge would still take, and a withdrawal
  waits instead of taking a second token for good. A deploy restarts the
  node, and so the bridge, before it replaces the app, so the browser
  wallet does not meet an older bridge there.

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

The withdrawal pays only the size fee: `paid + fee == value`. `/status.fees`
gives that fee per script type for a payout with one input and no change; a
payout that needs more inputs is larger and pays more. Any omitted dust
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
completion and the confirmation depth check. A sigil that landed behind
another entry under its key after the prepare proof's excluded point, so
that the proof does not complete against it, makes the attempt `rejected`,
with a `reason` saying so, rather than waiting: a sender must not make the
bridge hold payment data without limit by publishing a conflicting sigil
first, and only the sender can tell spam from its own sigil. Settlement weighs
a rejected claim no more, and the same handoff sent again is refused (`422`)
without a write; the sender hands over a newer prepare proof for the same
sigil, which replaces it. Behind the sender's own other sigil there is none,
and the claim stays `rejected`. The bridge marks the claim `expired` when the
sigil's expiry evidence, made from its own ledger (as
`/non-inclusion-range/{nullifier}/{anchor}/deadline` serves it), verifies
against the sigil's entry `(d, t)`: no admissible block holds it. If pruning
leaves the evidence unavailable, the claim stays `acknowledged` for retry.
Any unpaid pending claim can be replaced with a verified later pending handoff
(one whose prepare proof excludes through a later anchor) or a completed coin. A completed coin can be replaced only when its time
lacks complete publication evidence and the replacement coin's time has it;
different proof bytes alone do not append another claim record. This also
covers superseded sigils and completed claims waiting for absent or rewound
publication evidence. A recorded on-chain payout makes the claim final.

A completed coin is paid once the DA block that carried the whole ledger
block at its time has depth, and the publication index knows that block
only when it indexed every carrier of it together: not for an anchor that is
no block's own root, a block the index holds only some carriers of (a
reorganisation that did not land it whole again), or an index entry written
before completeness was recorded. Such a claim stays `acknowledged`, since
its coin may be as good as any other, and is not waiting for confirmations:
it reports `reason` saying that no complete publication of its anchor's
block is indexed. It settles with no further request if the index comes to
hold the block, and its wallet can replace it at any time with a completed
coin at an indexed time. The reason is kept in memory, set by the first
settlement pass after a start. A held completed coin is checked once per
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
The default depth of 1 gives no reorg margin.

A wallet is configured with the bridge's address alone (`withdraw`:
`--withdraw`, `[wallet] withdraw`, or `withdraw` in the browser's
`network.json`) and learns both ways to withdraw from `/status`: the bridge's
key, for Bitcoin withdrawals, and the Lightning payout service's URL. It
withdraws only where the answer names both. `/status` is unsigned, the key,
the URL and the policy included, so the wallet trusts the configured
address's transport for all three: whoever answers at that address chooses
the key a new withdrawal's acknowledgements are checked against and the
service a new Lightning payment is paid to. The wallet does not pin the key
in its settings. It keeps the key it was told with each withdrawal, from
before the coin is made, and the service's URL with each Lightning payment,
so a later change at the address affects neither: an acknowledgement
authenticates a claim only against the key the withdrawal was made for.
The bridge's acknowledgement is a record of what was claimed, which
the sender keeps; it promises payment only on finalisation. A withdrawal has no
refund path, so a bridge that never pays strands the coin: the trust deposits
would place in the bridge's custody, extended to its liveness, and in this
demo the bridge's entire operation.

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
network prefix of `da`: `rscsv` for `memory`, `scsv` for `bitcoin`, `tscsv` otherwise.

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
**pending coin** — the payer's prepare proof, the coin's opening in the pending
tree it states, the signed sigil and the publisher's receipt — posted as soon as
the publisher has accepted the sigil, or the whole **coin**, posted once the
payer has ratcheted on the sigil, with a prepare proof of its finalisation. A wallet also posts other
[courier messages](docs/spec.md#courier-messages) (introductions, payment
requests, cancellations, declines and contact updates, carrying cards and requests as
bech32m text) to a contact's mailbox. The wallet opens an entry anonymously or,
on a mailbox kept for a contact, under that contact's card keys, and acts on the
message it holds; it keeps a pending coin only if
its prepare proof and opening verify and its receipt verifies under the
network's receipt key, and the pinned validator attests the sigil's anchor.
The wallet retains separate replacement candidates within local count and byte
limits. A landed handoff can be verified and credited directly even when the
queue is full; an unknown anchor or unlanded overflow is deferred without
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
campaign day during a fixed run of days, and, with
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
| `GET /status` | `{ amount, first_amount, daily_claims, balance, providers, issuer, today, campaign, token_keys, places, created_before, welcome_amount, welcome_available, welcomed, enrolled, request, sign_ins, withdrawals? }`: what a day's token and a first token pay, what the faucet holds (the balance its wallet has saved, read again after every payout and at the end of every background cycle, which publishes, ratchets and pulls its courier, whatever each step returned), the logins its campaign takes (`github`, `x`; `[faucet] campaign_providers`, by default every one configured), the stable name its tokens are issued under (`[faucet] issuer`, defaulting to `[faucet] url`), today (the date on which this campaign day began, in days since the Unix epoch, with each day starting at `[faucet] campaign_start_hour_utc`, default 0 UTC), the campaign (`{ start, days }`: its first day and how many it runs; `null` with none configured or once it is over; for a repeating campaign, `[faucet] campaign_repeat`, the window under way, with `repeat: true`, a field absent otherwise: the next window, with new keys, starts on day `start + days`), the keys its tokens are signed with (`[{ day, key }]`, a compressed P-384 point in hex: the first tokens' key under day `0`, then one for each day from the campaign's (or window's) second; empty with no campaign), how many more accounts may enrol today (`null` with no limit or outside the campaign), the date an account must have been made before (`YYYY-MM-DD`, or `null`), and the welcome amount (`null` without a welcome listener). `welcome_available` is true when the listener is enabled and a new welcome fits the remaining unreserved balance, the day's share of `[faucet] welcome_budget` and queue capacity; concurrent claims or welcomes can change it before a request arrives. `daily_claims` is `false` while `[faucet] daily_claims = false` has the faucet pay no day's tokens (`POST /redeem` answers them `paused`), and `true` otherwise; `amount` still gives the configured daily amount, and `token_keys`, `campaign` and `places` are unchanged by it, since sign-ins and token issuance go on. `welcomed` is what welcomes have paid in all, settled batches only (welcomes made so far are `welcomed` over `welcome_amount`, while that is unchanged), and `enrolled` how many accounts have enrolled in the campaign or window under way (`null` when none is open); the external monitor's digest reads both. `request` is the faucet's own payment request for any amount, on its wallet's first address and `[faucet] courier`; the faucet pulls that courier every few seconds, so coins sent to it can be paid out again. `sign_ins` is `{ since, providers }`: how sign-ins have ended at each provider, counted when the provider sends the browser back to a campaign's, the names service's or a withdrawal sign-in (the last only as `verified`, `failed` or `denied`). `since` is when the faucet started counting (Unix seconds, wall clock): the counts are kept in memory only and start at zero on every start, so a later `since` means a restart. `providers` maps each configured provider (`github`, `x`) to `{ verified, failed, denied, inactive, young, last_verified, activity }`: `verified` counts sign-ins whose account the provider gave, whatever the campaign or names service then answered (young, inactive, full, already enrolled or enrolled before included); `failed` those where exchanging the code or reading the user info failed (the faucet logs `login failed` with the cause, never a token, code or account id), campaign sign-ins whose user info lacks a count a set `min_followers` or `min_posts` needs (logged as `the x user info has no follower count` or `post count`, with the pointer), and GitHub campaign sign-ins whose contributions `min_prior_contributions` or `min_recent_contributions` needs could not be counted (logged as `login failed` with the cause), which are not `verified` (names sign-ins do not need the counts and are counted as `verified`); `denied` those the provider returned without a code, as when the user cancels there, which is not a failure; `inactive` the campaign sign-ins turned away as `inactive` for too little activity, and `young` those turned away as `young`, made on or after `[faucet] created_before`, each also counted as `verified` (neither stores a handle or an account id; the sign-in record below logs the id); `last_verified` is the Unix seconds of the latest verified sign-in, `null` with none since `since`. `activity` buckets the numbers the provider's campaign gate read, `{ passed: { <number>: { <bucket>: count } }, inactive: { … } }`: `passed` counts the campaign sign-ins past the age cutoff and the activity minimums, whatever the campaign then answered (enrolled, already enrolled, full, later or closed) and also when the enrolment record then could not be written, and `inactive` those turned away as `inactive`; those turned away as `young` or `enrolled_before` are not bucketed, and a sign-in is counted under a number only when that number was read. Together the two show where each minimum lies to within a bucket; that gives nothing away, since the minimums are configuration an operator may publish, and the callback's `inactive` answer still names no threshold. GitHub's are `prior_contributions`, those dated before `created_before` (buckets `0`, `1`, `2-4`, `5-9`, `10-19`, `20-29`, `30-49`, `50-99`, `100+`), and `recent_contributions`, those of them in the 365 days before it (`0`, `1`, `2-4`, `5-9`, `10-19`, `20-49`, `50+`), both read whenever `min_prior_contributions` or `min_recent_contributions` is set and the query is made (`GET /callback`, below); X's are `followers` (`0-9`, `10-19`, `20-49`, `50-99`, `100-199`, `200-499`, `500+`) and `posts` (`0-4`, `5-9`, `10-19`, `20-49`, `50-99`, `100+`), read on every campaign sign-in whose user info has them, minimums set or not. Every bucket is present, at zero until counted; they reset with the other counts. Each sign-in so bucketed, and each one turned away as `young` or `enrolled_before`, is also logged as one line, `faucet: sign-in record provider=<github|x> outcome=<verified|inactive|young|enrolled_before> new=<true|false|-> created=<YYYY-MM-DD|->`, then `prior_contributions=<n|-> recent_contributions=<n|-> updated=<YYYY-MM-DD|-> followers=<n|-> following=<n|-> repos=<n|-> gists=<n|-> profile=<letters|none>` (GitHub) or `followers=<n|-> posts=<n|-> following=<n|-> listed=<n|-> likes=<n|->` (X), then `addr=<address|-> net=<network|-> start_net=<network|-> agent=<8 hex|-> lang=<8 hex|-> secs=<n> id=<account id|->`: `new` is whether the sign-in enrolled the account (`false` for one enrolled already, `-` when nothing was enrolled, including when the gate passed the account but its enrolment record could not be written), `created` the day the account was made, and the rest is explained under [Sign-in record](docs/wallet.md#faucet); it carries the account's numeric id at the provider and the client's address, neither of which `/status` ever shows, and no handle, name, token or wallet. A callback for no login on record (expired, used, or another browser's) is not counted. The external monitor reads them to alert when a provider's sign-ins keep failing. `withdrawals`, present only when the faucet serves the withdrawal sign-in, is `{ providers, wait_days }`: the logins it takes and the days an account no earlier campaign enrolled waits, from its first withdrawal sign-in or from enrolling in a campaign meanwhile. Clients ignore fields they do not know, and retry clients hide the welcome action if `welcome_available` is absent. |
| `GET /login/{provider}?tokens={requests}&first={day}` | Starts a login for the wallet's token requests: one `TokenRequest` for the first token, then one for each campaign day after `first`, in order, in hex; `first` is the faucet's `today`, or yesterday in the ten minutes after the campaign day changes, for requests made just before it. `303` to the provider's authorization page (authorization-code flow with PKCE; GitHub's with `prompt=select_account`, so a browser signed in there can choose another account), setting the cookie `glass_faucet_state` to the login's `state` for ten minutes (`Secure` when `[faucet] url` is https). `403` when the browser's `Sec-Fetch-Site` is present and neither `same-origin` nor `same-site`: a login starts from the app on the faucet's site. Outside the campaign it goes back to the app at once with `faucet=closed`; requests that are not those of a sign-in on `first`, or a `first` that is neither today nor, in those ten minutes, yesterday, with `faucet=request`. `404` for a provider not configured, or not one of `[faucet] campaign_providers`. No payment request or address is sent. |
| `GET /callback/{provider}?code=&state=` | Where the provider sends the browser back. The `state` must be a login started here, not expired or used, and equal the cookie; the code is exchanged for a token, which reads the account's id and creation date from the provider's user info (with X, also its follower and post counts, `public_metrics`; with GitHub and `[faucet.github] min_prior_contributions` or `min_recent_contributions`, the same token then counts its contributions, below); the login's token requests are then put on record for the account. Nothing is paid. Always `303` to `[faucet] app` with `faucet=` the outcome (a names sign-in's, its `state` beginning `names.`, goes back to `[names] app` instead, or, for one the CLI started, answers `200` with the names service's result page, below; a withdrawal sign-in's, its `state` beginning `withdraw.`, comes back with a fragment instead, next row): `issued` with `provider=` the login's (the requests are on record, also when the same requests were already; `POST /tokens` answers them), `claimed` (the account is enrolled with another wallet's requests), `enrolled_before` (with `[faucet] new_accounts_only`, the account enrolled in the earlier campaign whose records are at `[faucet.withdrawals] prior_records`; checked before the cutoff and the minimums, with no contributions counted, and nothing is put on record), `young` with `before=` the cutoff (the account was made on or after `[faucet] created_before`; nothing is put on record), `inactive` with `provider=` the login's (an account past that cutoff has fewer followers or posts than `[faucet.x] min_followers` or `min_posts`, by X's `public_metrics`, or fewer contributions dated before `[faucet] created_before` than `[faucet.github] min_prior_contributions`, or fewer in the 365 days before it than `min_recent_contributions`; nothing is put on record; the thresholds are not given; user info without a count a set X minimum needs ends in `failed`, whatever the account's age. GitHub's contributions are counted in one GraphQL query (`POST https://api.github.com/graphql`, or `[faucet.github] graphql_url`) with the user's own token, under no scope, so public activity only: `viewer`'s `contributionsCollection`s from the account's creation day to the end of the day before the cutoff, each spanning at most 365 days (GitHub refuses more than a year), and one more of the 365 days that end the day before the cutoff (from the creation day, if later), each summing `totalRepositoryContributions`, `totalIssueContributions`, `totalPullRequestContributions` and `totalPullRequestReviewContributions`; never commits, which GitHub dates by their author date, which can be backdated. The query is made only when its answer can matter: not for an account too young or without a creation date, not with no campaign window open for the sign-in, and not for an account already enrolled, which is not checked again; a refusal, an answer with `errors` or one missing a count ends in `failed`, its `login failed` log line giving the bounded excerpt below. The token is used for the user info and this query and then dropped, never kept or logged. Unset, there is no minimum; `min_followers` or `min_posts` under `[faucet.github]`, `min_prior_contributions` or `min_recent_contributions` under `[faucet.x]`, or either without `created_before` is a configuration error. Names sign-ins are not held to them), `later` (today's places are taken; there are more tomorrow), `full` (every place in the campaign is taken), `closed` (the campaign ended meanwhile), `expired` (also a login dropped for newer ones beyond 10 000 under way), `denied` (the provider reported an error, e.g. the user declined), `request`, or `failed` (the provider failed, or the record could not be written; when the provider refuses the user info, the faucet's `login failed` log line gives its HTTP status and the first 300 characters of its error body, control characters and newlines replaced so it stays one line). For a login started with `names=1` where `[names]` is enabled and the provider is X, the verified account is X's word on who holds its handle whatever the campaign answers: once X has answered, and before the cutoff, the activity minimums or the campaign is checked, the names service suspends the bindings it shows stale and drops the names codes it supersedes, as `GET /names/login/x`'s callback does, so a sign-in that comes back `claimed`, `young`, `inactive`, `full` or any other outcome still stops lookups handing out a former holder's binding (one that cannot be saved is refused from memory, `503 storage`, and the outcome is the same). With `issued` for a login started with `names=1` (`GET /login/x?tokens=&first=&names=1`: the faucet page sets it only for a visit a wallet launched; it grants nothing) where `[names]` is enabled and the provider is X, the return also carries, in its fragment, a names sign-in code for the account, `#names=signed_in&code=<code>&handle=<handle>&id=<X id>&service=<origin>`, `service` the origin of `[faucet] url`, under which this faucet serves the names service that issued the code (a label the faucet page and the wallet compare with the names service they are configured with before offering or registering the code; nothing is sent to it), issued as `GET /names/login/x`'s callback issues one, at the same step that suspends stale bindings (none when that cannot be saved), and held back until the campaign answers, for the faucet page to offer to the wallet: it binds nothing until the wallet registers it (`POST /names/register`). The account's handle is recorded once per sign-in: a newer sign-in for the same account or handle recorded while the campaign's answer is pending drops the held code, and the return then carries none, so an older sign-in never undoes a newer one. No other outcome, provider or login carries one (its code is withdrawn), and the campaign's outcome is the same either way. |
| `GET /withdraw/login/{provider}?code={post code}` | With `[faucet.withdrawals]` only: starts a sign-in for a [withdrawal pass](#sign-in) bound to the wallet's post code (`shielded-` and 12 lower-case hex digits). Needs no campaign. `303` to the provider, with the cookie and callback of `GET /login/{provider}`; `403` from another site, as there; `404` for a login `status.withdrawals.providers` does not list; `400` for a `code` that is no post code. The callback answers `303` to `[faucet] app` with the outcome in the fragment, `#withdraw=<outcome>&provider=<github\|x>`: `pass` with `pass=` the signed pass in hex, good for ten minutes, which the wallet sends the bridge's `POST /tokens` as it is; `wait` with `at=` the Unix time from which the account can get one, by signing in again; `young` (made on or after the cutoff, or undated); `inactive` (below a minimum; which one is not said); `unknown` (a GitHub account no earlier campaign enrolled); `denied` (the provider reported an error, e.g. the user declined); `failed` (the provider failed or left out what a check needs, or a record could not be written); `expired` (no such login under way here). `provider` is left out only when an `expired` or `failed` sign-in's login is not known. A pass may name rules that flagged this sign-in or an earlier one of the account: the bridge then holds the account for review, and signing in again gives no pass without them. What each check reads, the rules and what is kept are in [Withdrawal sign-in](docs/wallet.md#faucet). |
| `POST /tokens` | Body `{ "tokens": "<token requests>" }`: one request for every key in `token_keys`, in their order. `200 { "start": day, "tokens": "<token responses>" }` when the first token's request and those for the days after some campaign day are a sign-in on record: the day of that sign-in and one `TokenResponse` for the first token and for each day after it, signed with its own key. Repeatable, and needs no sign-in: a restored wallet does not know when it signed in. `404 { "error": "unknown" }` otherwise, and once the campaign is over. |
| `POST /redeem` | Body `{ "token": "<token>", "request": "<payment request>" }`: a claim. Pays `request` `[faucet] first_amount` for an unspent first token on any day of the campaign, or `[faucet] amount` for today's unspent token. `{ "outcome": o }` with status `200` `paid` (the sigil is accepted; the proof follows through the request's courier once it lands), `409` `spent` (redeemed already: paid) or `pending` (another claim holds the token and is still being paid; it spends the token if it pays and releases it if not, so the wallet keeps it), `400` `token` (not this faucet's token, not one for today, or no campaign running) or `request` (another network, a courier other than `[faucet] courier`, or an amount other than the token's), `403` `paused` (a day's token while `[faucet] daily_claims = false`: not spent, so it is paid once daily claims are back on, on its day), `503` `empty` or `busy` (the last payout did not land within two minutes), `502` `failed` (the network failed before a coin was made, or the token could not be put on record: nothing is paid). Only `paid` spends the token. A claim whose answer is lost to a faucet restart is retried with the same token: `spent` if its coin was made, which the faucet then publishes, and paid as a first try if not. May take up to two minutes while an earlier payout lands, so this route's request timeout is three minutes, not the other routes' one: past it the answer is a `503` with no body, the claim itself runs on to its end, and a retry with the same token is answered `pending` or `spent`, or paid if it was released. |

On `[faucet] welcome_addr` only, a loopback address apart from the public API
above, for the wallet app's server on the same host:

| Route | Returns |
|---|---|
| `POST /welcome` | Body `{ "request": "<payment request>", "level": l }`, `l` the proof-of-work level the app's server asked for this welcome (a small whole number, 0 when left out). `202 { "queued": n, "payment_status": s, "payment_coins": [...] }` once the welcome is queued (`n` the queue's length), paid `[faucet] welcome_amount` (default ₿ 5) in a later batch, many payees on one sigil. With `[faucet] welcome_sigils_per_day` a batch on a sigil of its own waits for that budget (a burst of 10, then that many a day, kept in memory), while a claim's sigil carries waiting welcomes at any time; under load welcomes wait in the queue and share the next sigil. The queue is paid lowest level first, levels 1 to 3 counting as one, and in the order they came among those, a welcome a batch passes over moving up one level, down to 0 (so it reaches level 0 within at most 10 batches, and then waits only behind welcomes that came before it: about 10 more batches of 100 with at most 1,000 queued). The level does not decide admission, which reserves budget and balance first come first served; once queued, if a claim leaves less than the queue needs, the queue's order decides which are paid first, and the rest wait or are dropped once the faucet can pay none; a retry of a queued mailbox keeps its place whatever level it names. Acceptance admits the request; publisher preconfirmation follows only after a payout is made and accepted. The background delivery worker uploads its finalised proof after the sigil lands. The faucet defers uploads while preparing or settling payouts and releases its wallet lock for each courier call. Welcomes are keyed by the request's courier mailbox `H_addr(Q, b)`, not its address `b`: a request naming the same `b` under another mailbox key is a different payee. Retries of a queued recipient mailbox return `202` without another queue entry; retries of a mailbox already in persisted sent history return `202 { "queued": 0 }` without another payment, including pending publication or failed delivery and previous login payouts. A retry of a paid mailbox also schedules re-delivery of proofs for its existing transfers, including already Delivered transfers whose courier entries may have expired; it never creates another coin. Proofs are built from the current account state and may differ from the first delivery, but each prepared proof is retained across failures within that recovery request. Re-delivery requests coalesce by mailbox, with at most 1,000 pending mailboxes (`503 { "error": "full", "recovery": true }` beyond that, so the app's server does not take it for a backlog of new welcomes). A retry during active recovery does not restart it or resend completed transfers; later payouts to the same mailbox use normal delivery. Successful transfers complete independently; preparation, upload or persistence failures remain queued only until twelve upload rounds or two minutes from the first HTTP upload, whichever comes first. A round counts only when at least one HTTP upload begins; proof preparation, wallet-lock waits, and skipped uploads spend no upload budget. Queued requests do not spend attempts or expire before their first turn. Each recovery schedules retries at least five seconds after its own preceding attempt finishes, independently of worker wake-ups for other mailboxes. Ready recoveries run before the normal backlog; recovery gets a bounded turn starting uploads for at most five seconds per pass, allowing in-flight uploads to finish. Normal delivery yields after five seconds only for a due recovery that is not in preparation-only backoff, and otherwise drains without a turn limit. This readiness decision is made once when the normal turn reaches five seconds and cached for the rest of that turn; a cheap generation check yields to newly admitted requests without rescanning the maps, after any in-flight upload finishes. Preparation-only failures have a separate limit of twelve failed rounds or two minutes from the first actual preparation error; reaching either limit removes the recovery. Wallet-lock waits or skipped turns with no error do not consume either budget. Only already Delivered transfers enter recovery; Pending, Confirmed and DeliveryFailed payouts remain eligible for ordinary delivery regardless of recovery requests. Expiry is checked before each transfer and immediately before its upload, including after waiting for the wallet lock. An upload already in flight may finish after expiry and have its result recorded, but no further uploads start for the expired request. A dedicated worker wakes immediately on a recovery request, releases the wallet lock during courier calls, and otherwise waits five seconds after each completed delivery pass before retrying, without catching up missed timer ticks. Recovery progress is in memory. Submit another `POST /welcome` for the same mailbox if recovery ends without delivery or a restart interrupts it; this retries the existing transfers without another payment. A `202` acknowledges scheduling, not successful delivery. Its additive `payment_status` is the sender's admission state, decided under the queue lock: `new` for a newly queued payment; `pending` for a mailbox already queued, or paid with a sent transfer not yet Delivered (its first delivery is under way); `redelivering` for a paid mailbox whose transfers are all Delivered, now scheduled for proof re-delivery. None establishes receipt or credit by the recipient. The optional `payment_coins` lists all exact sent coin identifiers for this mailbox as sorted, deduplicated 32-byte hex strings. It is captured with admission under the queue lock, includes welcome and login payouts, and is rebuilt from persisted sent history; it does not identify payout purpose or establish recipient credit. An empty list means no coin existed at admission, while omission leaves identities unknown. Sets above 10,000 coins are omitted entirely rather than truncated. The app server forwards validated metadata with `welcome: true`; clients require every exact target to be credited before settling recovery. Older clients ignore the additive field, and older faucets may omit it. No signing, keyfile, consensus or protocol encoding changes. Re-acknowledging an already Delivered transfer neither rewrites the keyfile nor emits another delivery event. Deduplication survives restart with the same faucet wallet; unpaid queues are in memory and must be requested again after restart. `400 { "error": "request" }` for a request the faucet cannot pay (as `/login`'s), `503 { "error": "empty" }` when the faucet holds less than this welcome and every one queued before it (a `202` reserves its coins), `503 { "error": "full" }` with 1,000 queued. |
| `POST /welcome-status` | Body `{ "request": "<payment request>" }`, validated as a welcome request. `200 { "payment_coins": [...], "queued": q }` reads the same complete exact target set under the welcome lock without admitting a payment, reserving funds, expiring or scheduling recovery, or waiting for the wallet. Empty means no payout has been made; the field is omitted for sets above 10,000 coins. `q` is `true` while the request's mailbox is in the welcome queue (waiting for a batch, or in one being paid), `false` otherwise; the queue is in memory, so after a restart it is `false` until the request is welcomed again. Targets include every payout kind to the request's mailbox and establish neither recipient credit nor payout purpose. The response is `Cache-Control: no-store`. `400 { "error": "request" }` for an invalid request; queue capacity and balance do not gate inspection. |

The app server proxies `POST /welcome-status` to the sibling of its configured
`FAUCET_WELCOME_URL`, accepts at most 8 KiB of JSON, and forwards only a validated
complete target list, and `queued` when the faucet gives it as a boolean,
after a single-use ALTCHA proof-of-work challenge. An initial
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
The app server's `POST /welcome-status` also falls under its
[request budgets](#web-app-request-budgets).

## Web app request budgets

The web wallet's own server (`web/server.js`) serves the app's files and
answers `POST /create` and `POST /welcome-retry` (wallet admission behind
proof of work, [web app: Captcha](web/README.md#captcha)), `POST
/welcome-status` (above), `GET /report`, `POST /report` and `POST
/report/challenge` ([below](#report-an-issue)), and `GET /metrics` and `POST
/metrics/<milestone>` ([web app: Metrics](web/README.md#metrics)). Every
request it receives first takes a token from per-client token buckets
(`requestBudget` in `web/create-handler.js`), each counted at the client's address (an IPv4
address or IPv6 `/64`) and its network (an IPv4 `/24` or IPv6 `/48`); a
request must fit both tiers of every budget that covers it:

| Budget | Covers | Address: burst, refill | Network: burst, refill |
|---|---|---|---|
| General | every request | 600, 2/s | 2400, 8/s |
| Admission | `POST /create`, `POST /welcome-retry`, `POST /welcome-status`, `POST /report`, `POST /report/challenge` | 60, 60/min | 240, 240/min |
| Milestones | `POST /metrics/<anything>` | 20, 20/hour | 100, 100/hour |

A request that does not fit is answered `429 { "error": "busy", "retry_after":
s }` with `Retry-After: s`, `s` the whole seconds (at least 1) until it would,
before its body is read or its handler runs, so a refused milestone post is
not counted. A page load (a `GET` marked `Sec-Fetch-Dest: document`, or with
no such mark one that accepts `text/html`) is answered the same `429` and
`Retry-After` with a short HTML page and `Refresh: s`, so the browser loads
it again by itself. For a path under `/sdk/` either answer carries
`Access-Control-Allow-Origin: *`, so a page of another origin can read it.
A refused request takes no token from any budget; one covered by two budgets takes from each only when both fit. The routes' own limits apply
after these. The client is the last `X-Forwarded-For` address from a loopback
peer under `TRUST_PROXY=loopback`, else the connection's address; under
`TRUST_PROXY=loopback` a loopback peer with no usable forwarded address (a
process on the host) is not limited. Buckets are kept in memory by keyed hash
of the prefix, at most 50,000 clients per tier per budget; a client that finds
a tier full, after buckets refilled to their burst are dropped, is not limited
at that tier. `REQUEST_LIMITS=off` turns the budgets off.

The app server's `POST /create` (a new wallet's `{ request }`) and `POST
/welcome-retry` (a saved request, asked again) share one admission exchange
([web app: Captcha](web/README.md#captcha)): `200 { "challenge": … }` to solve
and send back as `{ challenge, solution, request }`; `200 { "welcome": true,
"payment_status", "payment_coins" }` once the faucet took the welcome; `200 {
"welcome": false, "error" }` when it was refused, `error` one of `request`,
`empty`, `full` and `unavailable` (the faucet's) or `limit` (the app
server's own: the client, by address, network or, for a hosting, VPN or Tor
address, operator, is at its hourly or daily cap of new welcomes; `/create`
answers it before any challenge is made or checked); `429 { "error": "busy",
"retry_after" }` past the client's share of challenges; `415` for any other
body than JSON; `400 { "welcome": false, "error": "request" }` for a retry
with no request. `GET /welcome-retry` answers `{ "enabled" }`, whether there
is a faucet. A capped client's `/welcome-retry` is given the challenge
all the same, and recovers the proof of a request the faucet already took:
one this server had it accept in the current or previous UTC day, or one
`/welcome-status` says it paid or still has queued, looked up once the
challenge is solved. Any
other is then answered `limit`, or `unavailable` when the faucet cannot be
asked. A repeated initial `/create` request gets its first
answer, caps or not. Without a faucet there are no caps: `/create` answers an
admitted request `{ "welcome": false, "error": "disabled" }`, the browser
mints the wallet's coins, and `/welcome-retry` answers `503 { "welcome": false,
"error": "disabled" }`.

The app server's `GET /metrics/admission` answers that exchange's counts for
the current and the previous whole clock hour (UTC), `Cache-Control:
no-store`: `200 { "hour", "current": { "since", "requests", "welcomed",
"refused", "challenged", "top_network_share" }, "previous": { … } }`. `hour`
is the current hour's start and each `since` the later of its hour's start
and the server's start (ISO 8601, UTC): the counts are in memory only and
start at zero with the server, so a `since` after its hour's start marks an
hour only partly counted. `requests` counts the `/create` and
`/welcome-retry` requests that reached the client's caps and levels,
`welcomed` the new welcomes the faucet queued, `refused` the `limit`
answers, `challenged` the challenges handed out, and `top_network_share`
the fraction of `requests` from the busiest one IPv4 /24 or IPv6 /48 (two
decimals, 0 with none). The answer is aggregate and public: the share says
one network is busy, never which, and no address, prefix or hash of one is
in it ([web app: Metrics](web/README.md#metrics)).

## Report an issue

The web wallet's own server (`web/server.js`, the wallet's origin) takes
reports from its Report an issue form and files each as a GitHub issue under a
GitHub App's installation token (`web/report-handler.js`), so reporters need
no GitHub account. Off unless `REPORT_GITHUB_APP_ID`,
`REPORT_GITHUB_INSTALLATION_ID` and `REPORT_GITHUB_PRIVATE_KEY_B64` are all set
and the key parses ([web app: Report an issue](web/README.md#report-an-issue)).
Every answer is `Cache-Control: no-store`.

| Route | Returns |
|---|---|
| `GET /report` | `{ "enabled": e, "contact": c }`: whether reports are filed, and whether a contact is kept (`REPORT_CONTACTS_FILE` is set and usable, and reports are on). |
| `POST /report/challenge` | No body. `200 { "challenge": … }`, an ALTCHA proof-of-work challenge at a fixed level 2, signed under a key of its own (derived from `CAPTCHA_HMAC_KEY` with `report`), so a creation or welcome-status solution is not taken here, nor one of these there. `429 { "error": "busy", "retry_after": s }` with `Retry-After` past the client's [request budget](#web-app-request-budgets) or its share of challenges (as `/create`'s) or while challenge making is backed up; `503 { "error": "unavailable" }` when reports are off. |
| `POST /report` | `Content-Type: application/json` (else `415`), at most 8 KiB (`413 { "error": "too_large" }` past it). Body `{ "challenge": …, "solution": …, "report": { "id", "what", "steps", "contact", "context" } }`: `id` 22–64 of `[A-Za-z0-9_-]`, required, the submission's (the form draws 128 random bits per draft), never published, since it is the receipt credential (a client never sends a reference: an unknown key); `what` 1–2,000 characters, not blank; `steps` up to 2,000; `contact` up to 200; `context` any of `build` (hex, ≤ 40), `network` (`main`, `staging` or `local`), `screen` (`[a-z-]`, ≤ 40), `user_agent` (printable, no backtick, ≤ 300), `language` (`[A-Za-z0-9-]`, ≤ 35). `200 { "issue": n, "contact": "saved" \| "failed" \| "none" }`, the new issue's number and whether the contact was kept (`none`: none given, or none kept). `challenge` and `solution` may be left out of a send that only asks after its id (the form's Check status): an `id` already filed in the last day (the newest 10,000 kept, in memory) with the same issue and contact gets that first answer again, before any of the route's own limits or challenge check (the request budgets still apply), without filing; one being filed waits for its answer, as does one whose send arrives while another of it is being verified. A filing GitHub refused is not remembered. One whose outcome is unknown (GitHub not answering, a timeout or a `5xx` after the create was sent) answers `503 { "error": "unknown" }`, keeps its place under the limits and is remembered as unknown, likewise for a day; it is never filed again. A later send of it (no challenge needed) lists the issues the GitHub App's bot opened (`<slug>[bot]`, from `GET /app`) updated since a little before the attempt, labels aside, and one whose body's generated `Reference` row (in the Context table, outside every fenced block of reporter text) holds the id's reference is its issue: `200` then, the contact saved. When none is listed, or GitHub cannot be asked, `503 { "error": "unknown" }` again. Once the id is forgotten (a day, the 10,000 newest, a restart) a send of it is a new submission, which may file a second issue. `400 { "error": "invalid" }` for an `id` filed or being filed with another issue or contact, for any other key at any level, a field of another type or past its limit; a `context` value failing its pattern is dropped, not refused. `400 { "error": "challenge" }` without an unexpired solved report challenge, or with one already spent (each nonce counts once). `429 { "error": "busy", "retry_after": s }` with `Retry-After` past the client's [request budget](#web-app-request-budgets). `429 { "error": "rate_limited" }` with `Retry-After` past a client's 5 reports an hour or 20 a day (`REPORT_HOURLY`, `REPORT_DAILY`, whole numbers ≥ 1; another value falls back to the default with a log line naming it). `503 { "error": "unavailable" }` when reports are off, after 100 issues in the UTC day (`REPORT_DAILY_TOTAL`, ≥ 0; 0 takes none), when GitHub refuses or cannot be reached (a refused report counts against no limit; one of unknown outcome holds its place), or when the store of spent nonces is full. |

The issue is built by `web/client/src/report-format.js`, which the form's
review uses too, so the reporter sees exactly what is published: title
`[report] ` and the first line of `what` (80 characters at most, then a
zero-width space after every `@` and `#`, so a mention or issue reference in
it stays inert), labels `user-report` and `network:main` or `network:staging`
(the `network` of the server's own `dist/network.json`, which also replaces
any `context.network` the client sends in the Context table; neither when it
names neither; the labels must exist in the repository, the server never
creates any), and a
body quoting `what` and `steps` in fenced `text` blocks longer than any
backtick run inside, so mentions, issue references, links and images in them
stay inert, then a table of the context, `|` escaped, ending with a
`Reference` row holding the submission's reference as inline code:
`base64url(SHA-256("shielded-csv report reference\n" + id))` cut to 22
characters (`reportRef`), which the server derives from the `id` it is sent.
The server finds a filing whose answer it lost by that row (`referenceOf`,
which reads only the generated table, never a row quoted in reporter text);
the `id` itself is never published, so reading an issue gives no way to ask
after it or to test a guessed contact against it. The contact is never
part of the issue: it is appended to `REPORT_CONTACTS_FILE` as
`{ "issue", "time", "contact" }` once the issue exists. A client is its address,
an IPv6 address by its `/64`, behind Caddy with `TRUST_PROXY=loopback` the last
`X-Forwarded-For` address; limits, spent nonces and filed submission ids are
kept in memory, so a restart resets them (after one, a send of a forgotten id
is answered `400 { "error": "challenge" }` without proof and files a new issue
with one). Nothing of a report, its contact or the client's address
is logged; a GitHub failure logs its HTTP status only.

## Lightning payout service

`glass lightning` (`[lightning]`, default port `:8160`), a separate process from
`glass node`: a Glass wallet of its own and an LND node, which pays Lightning
for coins paid to it. The service publishes one standing payment request,
naming no amount, on an address of its wallet, carrying the wallet's account
identity. A wallet pays that request as an ordinary payment through the
service's courier, with its payout instructions sealed with the coin as the
coin's note ([courier messages](docs/spec.md#courier-messages)), so the coin
pays the address those instructions derive
([notes with coins](docs/wallet.md#notes-with-coins)), and need not stay
online after that. Before a coin arrives the wallet only reads the service's
terms, an address's terms and a routing fee quote, and nothing is kept by it. Once the service holds the coin preconfirmed (its pending
handoff, with a receipt under the network's pinned publisher key), it pays the
Lightning destination; if Lightning keeps failing, it returns the coin to the
wallet's refund request. The service's operator is trusted with the coins in
between: in this demo it is the operator who also runs the publisher and the
bridge.

| Route | Returns |
|---|---|
| `GET /health` | `OK` while payouts and refunds may be made; `503` with the reason as text while they are held: a pause (below), the wallet not yet known to be current, LND's payments not yet looked through to their end by the last completed pass, or the payout log not writable (from a failed write until restart). `/status` names the same reason as `paused`. |
| `GET /status` | `{ network, min_sats, max_sats, fee_limit_sats, retry_secs, courier, request, opens?, closes?, paused?, token_required? }`, `Cache-Control: no-store`: the Bitcoin network Lightning is paid on (`signet` or `regtest`), the least and most one payout pays in sats, the largest routing fee cap the service accepts, how long a failing payment is retried before the coin goes back, the courier its standing request and refund requests name, the standing request, the [withdrawal window](#bridge)'s first and last days (`[bridge] opens` and `closes`, `YYYY-MM-DD` in UTC) when they are set, why payouts are paused when they are, and `token_required: true` when a coin pays only with a [withdrawal token](#post-gate) in its instructions (absent otherwise). A wallet makes no Lightning payment through the service outside the window or while it is paused. |
| `GET /address/{address}` | `{ address, min_msat, max_msat, metadata }`: a Lightning address's terms from its LNURL-pay service (the address lower-cased; its metadata verbatim), for a wallet to check and show before it pays. `422` with the reason as text when it does not resolve; `503` while 8 lookups are already under way, so that public lookups hold up no payment. For wallets that cannot ask the service themselves: a browser reads one only when its CORS headers are valid, and lnurl.mutinynet.com sends `Access-Control-Allow-Origin` twice. |
| `POST /fee-quote` | Send `{to, sats}` with the signed invoice amount or the total budget for an amountless destination. Returns `{fee_cap_sats}`, at most `fee_limit_sats`: the cheapest of LND's read-only graph estimates (no payment or probe is sent) to the payee and, for each of the invoice's first three route hints of at most three hops, to the hint's entry node plus the hint hops' own fees (BOLT 7 integer arithmetic), rounded up to sats once. A hint that starts at the service's own node costs only its later hops' fees, as the node pays itself none. A payee reached only by a private channel is not in the public graph, so its invoice's route hints are the only way to price it. `422` with the reason when no candidate has a route or the recipient amount would fall outside the payout limits. The wallet funds recipient amount plus the approved cap, and the payment is sent under a fee limit of that cap (at most `fee_limit_sats`). Unused reserve returns to the refund request after settlement. A coin whose instructions carry no cap is sent with no routing fee allowance: it is paid only over a route that charges none, and otherwise retried and returned. |
| `GET /payouts/{withdrawal}` | `{ id, state, amount, destination?, invoice?, preimage?, fee_msat?, reason? }`, `Cache-Control: no-store` (on the `404` of a payout not known yet too, whose coin may arrive a moment later), by the coin that pays the withdrawal or else its first coin. With `?refund=<address>`, the hex address a coin's refund request pays, only coins that go back there are looked at, and the answer names it as `refund`: a withdrawal whose coin was returned can be tried again with another coin, and each has a refund address of its own. `state` is `sending`, `paid` (with the invoice paid, its preimage and the routing fee in millisatoshis), `refunding` (once the coin can go back: credited, and due back, or its refund being made), `refunded` (its coin handed to the courier), `lost` (the payment to the service never landed) or `kept` (it cannot be returned: the operator's). A coin due back while still pending stays `sending`, its `reason` saying it goes back once the payment to the service lands: it may yet never land, and be `lost`, so its payer is not told it is coming back before it can. `reason` is why the coin is being returned or the last attempt failed, while it is not paid. `404` until a coin under the withdrawal arrives. |

**Instructions.** A coin's note is JSON `{ withdrawal, to, fee_cap_sats?, amount, network,
refund, metadata_hash?, salt, token? }` (`glass_wallet::lightning::Instructions`):
`withdrawal` 16 random bytes in hex, chosen by the wallet, which names the
payout (the bytes, in whatever letter case: the service keeps and answers the
id in lower case, and finds it by either spelling); `to` a Lightning address (lower-cased) or a canonical BOLT11 invoice;
`amount` the sats paid over Lightning; `fee_cap_sats` the routing fee cap the
payer approved (omitted when zero), the coin's own amount being `amount` plus
the cap; `network` the
Lightning network the payer took the service to pay on, as `/status` names
it; `refund` a signed payment request of the wallet's, naming no amount,
through the service's own courier; and, for an address, `metadata_hash`, the
SHA-256 in hex of its LNURL-pay metadata as the payer took it, which keeps the
note small whatever the metadata holds; and `salt`, 32 random bytes in hex,
chosen by the wallet with the withdrawal and sent again on every retry of it,
so the note, and the address it derives, cannot be guessed from the rest
however few destinations it could name; and, where `/status` says
`token_required`, `token`, a [withdrawal token](#post-gate) in hex. Instructions without a salt are not
read. The status of a withdrawal names its destination, so its id is the
only thing that reads it.

**Withdrawal tokens.** With `[lightning] bridge` set, the gated bridge's
internal URL (`https`, or `http` on a loopback address), and that bridge's
spend key (`[lightning] spend_key_file` or `GLASS_BRIDGE_SPEND_KEY`; without
one the service does not start), a coin pays only with a token of the
bridge's gate, which the service spends there for the coin's withdrawal
(`POST /tokens/spend`, [Post gate](#post-gate)) before it decides the coin. A
coin with no token, or one the bridge refuses as spent or not its own, is
returned with that reason. A coin that would go back for any other reason
(its amount, the day's cap, the window) spends no token. While the bridge
does not answer, a coin with a token stays undecided, asked about again on
every pull, and its status is `404`; it is neither paid nor returned until
the bridge answers, judged by the window at the time it was taken in. The
bridge answers a second spend for the same withdrawal as the first, so a stop
between the spend and the log's record of the coin costs nothing. A token
stays spent whatever becomes of the coin after it: if Lightning fails and the
coin goes back, if its sigil never lands, or if the day's cap fills while the
bridge is being asked. It is spent for that withdrawal, though, and a
withdrawal whose coins were all returned unpaid can be paid by a later coin:
one with the same id and token, and any destination, amount and cap. An id is
still paid at most once: while a coin of it is paid, being paid, of an attempt
whose outcome is not known, or due back and not yet being returned, any other
is returned (`another coin was paid for this withdrawal`). Without `[lightning] bridge` no token is asked for,
and the service pays withdrawals a gated bridge's tokens do not bound: it
warns so at startup when its config also has `[bridge.gate] issuer`.

**Bound coins.** The standing request carries the service wallet's account
identity (record 15, [payment requests](docs/protocol.md#payment-requests)),
and its address's mailbox takes note-derived coins, so a coin paid to it
with instructions pays not the request's own address but
`Address::of_note(identity, exact note bytes)`, which only those bytes open;
its handoff still goes to the standing request's mailbox. The service takes
a coin as a payout only if it pays the address its note derives
(`Wallet::derived_from_note`, from the address the coin pays and the note
kept with it, held pending or credited). Any other coin it holds
(one paid to the standing request's own address with instructions as an
unbound note, say) is no payout, whatever its note says: it is returned,
without a Lightning payment, to the refund request its note names if the
service can pay that one, with the reason "the coin was not paid to the
address its payout instructions derive", and kept, for the operator,
otherwise. A coin is decided once, so one held pending that came with no
note is not decided until it has a note or is credited: a coin to the
standing address may come first without its note, which the wallet takes
from a later handoff of it ([notes](docs/wallet.md#notes-with-coins)), and
the refund request in that note is then the one it goes back to.

What this gives the payer is a record that the coin it paid was committed to
those exact instructions. Two disclosures check it, apart: revealing the
coin's blind (the hash of the note) lets a third party verify that the coin's
recipient opens under the service's published identity; verifying the
Lightning destination and terms needs the exact note bytes, refund request
included. Neither establishes that the Lightning payment settled (only the
preimage the service returns goes as far as that), and the operator still
controls the Lightning payment: binding the coin to its instructions does not
make the service pay them.

Publishing the identity has a cost to the service's own privacy. The identity
enters the seeds of coins the service's wallet sends, so a recipient of
one of them (a refund) can verify a guess of the service's balance just after
that refund, if the relevant public key and balance are known or guessable;
one who can narrow both down can confirm the pair with their refund coin, and
may thereby link the service to a ledger key. Publishing the identity alone
does not reveal a balance at every refund. It reveals nothing of payers'
identities or balances through this mechanism; a payer who discloses its
payout note discloses the instructions in it. This is accepted for the payout
account, which is a public service; a second account making the refunds would
avoid it at the cost of another Glass payment before each refund, and is not
built.

**Startup check.** Before it serves, the service reads the standing request
it will advertise as a payer reads it (its signature verified) and checks it
against its own wallet: it carries that wallet's identity, its mailbox is of
an address the wallet issued that takes note-derived coins, and a coin to the
address the request derives for a test note is one the wallet's own receive
rule takes at that mailbox. A service wallet whose first address does not yet
take note-derived coins is opted in, and saved, before the request is signed.
Any failure stops the service from starting: a request published with
another identity, or on a mailbox that does not take such coins, would make
every payout coin one the service's wallet cannot receive, neither paid out
nor returned.

**Coins.** Each coin is a record of its own, and the service decides on
receipt, once, what it is for: a coin seen again, with whatever note, is the
same coin. A coin pays its withdrawal if it pays the address its
instructions derive (above) and they are well formed and match it: its amount within `min_sats`..`max_sats`; the
service's Lightning network; an invoice of that network, unexpired, naming
that amount or none, and not being paid by another withdrawal; an address
with its metadata's hash; it is the first coin under its withdrawal that
stands; it fits under the day's cap; and it arrives within the withdrawal
window (`[bridge] opens` and `closes`, read from the same config file: the
bridge's window, so both ways to withdraw open and close together). The
window judges a coin at the time the service took it in: when its wallet
verified the coin (a pending coin to be kept, a whole one to be credited),
logged (`{"event":"arrived",…}`, written and synced) before the wallet first
saves the coin; if that line cannot be written the coin is not taken, to be
taken again. The coins of one pull keep their own times however long it takes,
and a crash or restart at any point does not move them: no coin is saved
without its time. A crash between the line and the save leaves the time of a
coin never saved, which nothing acts on and which stands if the coin is taken
again. A coin sent before the close but first verified after it is returned (a
refund, which loses its payer nothing). A coin received within
the window is paid, or returned, as ever after the window closes, and refunds
are never held by it. Any other coin is returned at once,
without a Lightning payment, with the reason as the status's `reason`. A coin
whose refund request is missing or unusable, or names another courier than
the service's (a refund is posted only to the service's own courier, never to
a place a payer names), cannot be returned and is kept, for the operator.
Instructions the service cannot read (another build's) that name a usable
refund request are returned, as "the coin's payout instructions could not be
read"; the refund request is read on its own, so a malformed withdrawal id
loses only the id. Without one they are kept, under the withdrawal the
note names if it names a well-formed one, so their payer's status says
`kept` and why. Coins found by one pull are taken
in the order they were received, those already credited before those still
pending, and judged at the time they were seen. A coin the service's wallet
drops because its sigil can no longer land is `lost`: no new attempt is made
for it and it is never returned (an attempt already under way is still
followed), it counts toward no cap, and a later coin under the same
withdrawal pays in its place. A lost coin found again after all (its handoff
delivered once more) is returned once another coin of its withdrawal is paid
or being paid: no attempt is recorded for a coin while another of its
withdrawal is. The service rechecks the coin and its original UTC day's
capacity when it records a new attempt. A paid or in-flight owner takes
precedence in the withdrawal status. The payout log records the accepted Lightning
network and requires that network on restart before issuing another invoice
or looking up an in-flight payment. The log's first line names its format,
the LND node it pays through and the Glass wallet whose coins it records, by
the wallet's account identity in hex, the one its standing request carries
(`{"event":"format","version":1,"node":…,"wallet":…}`). Each coin has a
single `received` record. Before signing its standing request, the service
refuses a log of another format, node or wallet, a header missing the wallet,
or any unreadable complete line. Only a final line without a newline counts
as torn and is cut off. A refused log records payouts, so the service leaves
it in place for an operator to settle. The wallet is named because a fresh
wallet has no checkpoint (below) to hold the log to: opened with another
wallet, the log's coins, which only its own wallet holds, would read as
`lost`, any attempt under way would be failed, new payouts taken, and those
coins never returned. A service wallet
that holds coins it was paid, over a log that is missing or empty (a wallet
restored without its log), refuses to start too, rather than take those
coins for new ones and pay them out again. So does a log older than its
wallet: each line is hashed onto a chain, and before any payment is sent or
refund made the wallet is saved with the log's line count and chain head in
its application data; a log that does not reach that point (an older copy
restored, another service's) is refused, since it would pay again what it
no longer records. A refused log, and a log refused for its last line, is
left as it was, its torn last line too, for the operator to settle it by.

**Restores.** Restoring the service's state (its wallet and payout log, from
a backup or a snapshot, or a host whose storage lost acknowledged writes)
is an operator's event, not one the service recovers from by itself: its
files then remember less than LND and the ledger, which a restore does not
rewind. The service tells when they are behind, and pauses: it still takes
coins in and answers status, but makes no Lightning payout and no refund,
`/health` answers 503 with the reason and `/status` names it (`paused`), so
that a wallet pays nothing new through it. It pauses when:

- the wallet is an older copy of its account: the ledger holds a sigil
  under its next key (a refund made after the copy was taken), asked on
  every pass, so a refund that lands after the service started is found
  too (while the wallet's own sigil is pending the last answer stands, and
  a service that starts with one pending waits). Every proof service is
  asked for such a sigil first, so one that lags behind another proves
  nothing over it. The wallet is told current only then, and only on
  proof, a range non-inclusion proof as a payment is signed on, that the
  key is unspent from the wallet's anchor to a root the validator attests
  and no older than the newest tip any proof service names: a service
  that lags (an archive behind a vRPC that has pruned the publication,
  say), serves nothing, or not that far back proves nothing, and one whose
  tip cannot be read, or that names none, leaves the newest tip unknown,
  and the service holds. A service whose tip is behind the wallet's own
  root, as that root's history shows, holds nothing up.
  It needs an archive, which
  keeps the ledger's whole history, so that a wallet whose last payment is
  older than a vRPC's retention is proven current too;
- LND holds a payment carrying a coin's tag at a hash the log records the
  coin's attempt at as failed (a pasted invoice, or an address handing an
  invoice out again, keeps its hash, so a later attempt's outcome is not in
  the part of LND's listing still to be read): asked about every hash a
  coin was attempted at, and a pasted invoice's own, before the coin goes
  back (outside the wallet's lock, on a loop of its own so the mailboxes are
  pulled meanwhile, the credited coins due back a few a pass in turn, each
  judged again once the lock is taken), before each new attempt at the coin,
  and when an attempt finds an invoice paid;
- LND holds a payout carrying this service's tag, paid or under way, that
  the log records as no attempt of the coin the tag names (one made after
  the log was copied; a hash another coin was attempted at does not
  account for it, while any attempt of that coin does). Every
  payout carries a tag of the coin that funds it as a first-hop custom
  record (type `0x676c6173`, odd, so a peer that does not know it ignores
  it; a hash of the coin's seed, so the operator can tell which coin
  it paid, with or without the log). The record reaches LND's channel peer
  on the first hop: an intermediary on a routed payment, but the payee
  itself on a direct channel, which then sees the tag, opaque but the same
  across the coin's attempts. The service looks through LND's payments
  (`GET /v1/payments`, by payment index from a cursor the log keeps,
  starting at LND's first payment, without route data where LND can leave
  it out, as when asking LND's latest index, and with its route histories
  skipped while reading where LND cannot, a few pages per pass, each within
  the response limit, a page too large, with or without its route histories, asked again smaller) and logs each tagged one; a pass that does not
  read the listing to its end (a failed request, an error envelope even
  with 200, `payments` of the wrong type) leaves new attempts and refunds
  waiting until one does.

A pause is kept in the payout log (`{"event":"paused",…}`), so a restart
is paused at once, and a pause whose evidence a vRPC no longer serves, or
that LND was asked about once, does not lift with it. Until the wallet is
known to be current and the last completed pass read LND's payments to
their end (a pass under way does not hold), and while the payout log
cannot be written, payouts and refunds are held too, and `/status`
(`paused`) and `/health` (503) say so, so that a wallet pays nothing new
meanwhile. Each new attempt and refund is authorised again under the lock
it is recorded under, so a pause found while it was being prepared stops
it, and once more at the submission boundary, after the checkpoint is
saved (below), so a pause or hold that begins while the save waits stops it
too.

The operator settles a pause by putting back the newer wallet and log, if
they exist, or by settling the coins with LND and the ledger by hand and
starting over with a new wallet and log. A new log looks through LND's
payments from the first, so over the same LND it pauses on the earlier
wallet's payouts; `glass lightning --skip-lnd-history` goes on from LND's
latest payment instead (`{"event":"settled","to":…}`), and no payout LND
made up to it pauses the service: the operator's word that those are
settled. It is refused over a log that holds a coin, which may have paid
one of them, and taken over one that holds none, though it has looked and
paused on them, since no attempt of such a log can account for them; a
pause the log records (the wallet an older copy of its account) stands. A
wallet set aside by the service itself (below) needs no such word: the
wallet made in its place starts its log at LND's latest payment. The service has no
other command that marks a pause settled. The log is bound to the LND node it pays through, so
the service refuses to start over another node, whose history says nothing
of its payouts, and to the wallet whose coins it records, so it refuses to
start with another wallet, which holds none of them. The service needs LND 0.18.4 or later (first-hop custom
records), and asks without `omit_hops` (LND 0.21) in smaller pages where
LND refuses it. Two compound cases are not caught: a wallet restored from
a backup taken before it was first paid, with its log lost too, over an
LND node other than the one that paid (nothing then records which node
that was); and a restore made while a refund the newer state sent is still
landing, if the payer hands that coin over again before it lands (the
pause follows once it does). The operator who restores settles these by
hand.

**Caps.** `[lightning] min_sats` (default 100), `max_sats` (20 000) and
`daily_sats` (500 000) bound what is paid out. The day's cap counts the coins
received to pay their withdrawals, by the UTC day they arrive on, a returned
or lost one not at all; a coin that arrives when the day is full is returned. What LND
can pay bounds it further: a payment it cannot route is returned. A payer can
ask for a routing fee estimate before sending (`POST /fee-quote`), which
reserves nothing: it records nothing and holds no payout capacity or share of
the day's cap, so there is nothing to flood. The service holds a record
only for a coin it was paid, and pulls one mailbox. That one mailbox is
shared by every payer, under the courier's `mailbox_cap`: while it is full
(more handoffs than the cap between two pulls, or posts by anyone, since a
courier takes opaque posts), a payment to the service is made but its
handoff is refused, and the wallet hands it over again later
(`deliver_completed`, or `wallet withdrawals`), so it is paid late, not lost.

**Paying.** A pasted invoice is paid as it is. A Lightning address's
service is asked for a fresh invoice of exactly the amount on every attempt,
checked as `crates/node/src/lnurl.rs` checks one (signature, network, amount,
description hash against its metadata, a minute of lifetime left), so an
address never expires. An address is paid only under the metadata its
instructions name: an invoice fetched under other metadata fails the attempt.
Before each payment is sent, its invoice and hash are logged with the LND node
it is sent from and the fee limit it is sent under; after a lost answer or a
restart the payment is looked up by its hash on that node, under that limit,
never sent again, and a new invoice is fetched only once LND has said the last
one failed (or, a minute after the payment was handed to LND, that it never
saw it: gRPC's
NOT_FOUND from its payment tracking; any other 404, a proxy's or a missing
route's, is an error and leaves the attempt under way). LND keeps one payment
per hash, and a new send of a hash whose payment failed replaces it, so a
failed payment it holds of the attempt's hash for another amount (an invoice
naming no amount, tried at another by an earlier coin) is not this
attempt's: until this attempt reaches LND, if it ever does, that is what LND
answers, and it counts as LND having never seen the attempt, under the same
minute's wait. The minute runs from the moment just before the send, after
every check, not from when the attempt was logged, which can be minutes
earlier (below); it is not logged, so after a restart an attempt logged as
under way gets its minute from its first lookup in the new run, which is
after anything the earlier run handed LND. A failed payment of the very amount may be an earlier
attempt's too (another coin's, of the same invoice), and nothing ties it to
this send, so a failure found by looking up waits out that minute as well
before it stands; one LND answers to the send itself stands at once. A
payment of another amount that succeeded or is under way is an error, and
leaves the attempt under way. A payment's record,
looked up or listed, is read without its route history (`htlcs`, every
attempt and its hops, still checked as JSON), within the response limit, so a
payment with many attempts is still looked up and listed. A payment LND finds
paid settles the attempt only if it carries the coin's payout tag: the
attempt may never have been sent (a stop between logging it and sending it),
and a payment of the invoice made through the node outside the service is
not the coin's, so without the tag the attempt stays under way for the
operator. The log is bound to
its node (see above), and a lower fee limit does not hide a payment that
already succeeded. Before an
invoice is taken for a new attempt LND is asked whether it holds a payment of
its hash, paid or under way, of any amount (staging's LND also served the
bridge): with no payout tag of the withdrawal (one with it was taken for the
coin's attempt above), such an invoice is not this coin's, and the attempt
fails without sending. No two coins pay one payment hash. Attempts run one task per coin, so
a slow payment holds up no other, at most 16 under way at once: a backlog
(after a restart or a routing outage) is worked through in turn, the coins a
pass had no room for first in the next, rather than started all together.
They back off from 5 s, doubling, to two minutes between failures.

An attempt is logged, then the wallet saved with the log's new end, then
the payment sent. The save waits for the service's wallet, which the
mailbox pull, the check that the wallet is current (each proof service
asked) and the refund pass (ratchet, payment, publication and courier
deliveries) each hold across their network calls. Each call is bounded
(30 s, after a 10 s connect), but a pass makes several, so a slow or hanging
courier, publisher or proof service can hold an attempt back for minutes.
An address's invoice is fetched with only a minute of lifetime required, so
it may expire while the service waits.

A refund is logged the same way, then the wallet saved, then the payment
made. Both are authorised at the submission boundary, after the save and
just before the call that hands them over, by the same judgement that
allowed them to be logged (`Payouts::authorise`), so no condition is
checked before the save and forgotten after it. For a payout: its coin is
still held and still paid by this attempt, its retry window is open, no
other coin of its withdrawal is paid or being paid, the day's cap holds,
nothing holds or pauses payouts, its invoice has not expired, and no other
coin's attempt or payment LND holds has its hash. For a refund: its coin is
credited, due back and logged as this payment, LND was asked about every
hash the coin was attempted at, and nothing holds or pauses refunds. A
payout refused there is failed, never sent, and the next attempt judges the
coin afresh (an expired invoice is fetched again; a closed window sends the
coin back once credited). Refunds refused there are not made, none of them,
since they are the wallet's next payments in the order logged; each is
recorded as not made (`{"event":"unrefunded",…}`) at once, so its coin goes
back on a later pass, counted once, when nothing holds refunds.

A window remains between that judgement and LND, or the wallet, taking the
call, as both are awaited and no lock spans them. The wallet is held
through a refund's payment, and through a payout's judgement up to its
send, then let go so that a send, which LND may take half a minute to
answer, holds up no other loop; whether the wallet is current is decided
only while the wallet is held. So in that window only a pass through LND's
payments, or another coin's attempt looking up its own hashes, can record a
pause, and, for a payout, a pull drop its coin. The call going ahead
then pays nothing twice: it was logged and the wallet saved before the
judgement, so a payout sent is one of the log's attempts, looked up by its
hash and tag and never sent again, its coin never refunded while it is
under way, and a refund made is the wallet's payment the log names, checked
against its history. The pause stands, for the operator to settle with a
log that records what was made. A payout sent for a coin dropped in that
window is the loss any payout on preconfirmation risks: the coin could as
well be dropped just after LND took the payment.

**Refunds.** A coin that pays its withdrawal is returned only while no payment
of it is under way or unknown, once its retry window is over: `[lightning]
retry_secs` (default 600) from when it was received, or a pasted invoice's
expiry if that is sooner. A coin is returned only once it is credited (its
sigil landed): one held only preconfirmed may yet fail to land, and its refund
is never paid from other coins. The refunds due are made together, as one
payment of the service's wallet to each refund request, and delivered through
the courier: the wallet takes the refund the next time it pulls its mailboxes.
A refund counts as made (`refunded`) only once its coin is handed to the
courier; until then it is `refunding`, and the delivery is retried.
Refunds are made on one loop and carried on (published, delivered, ratcheted)
on another. Before a coin goes back LND is asked about every hash it was
attempted at, for up to 16 coins a pass, and a lookup that times out holds
that pass up; carrying on asks LND nothing, so a refund the wallet has
already signed is published and delivered meanwhile, and a slow LND delays
only the making of new refunds.

**Persistence.** Each step of each coin is appended to `wallet/payouts.jsonl`
under `[lightning] data_dir`, and synced, before it takes effect; the log is
replayed on start. A torn last line, from a crash mid-append, was never in
effect and is cut off before the log is appended to, so the next record is a
line of its own. A coin's note is kept with it in the service's wallet, taken
in the same save as the coin. A refund is logged as the payment of the
wallet's it will be, before it is made, and checked against the wallet's
history after, so it is made once. Like the faucet's, the payout wallet set
aside for a newer keyfile format, or for a network started anew, takes its
log with it: its coins' refunds are then the operator's to make. The payouts
LND made before are that wallet's, which no attempt of a new log could
account for, so the wallet made in its place starts its log at LND's latest
payment, as `--skip-lnd-history` does, and the service says so, naming
where the old directory went. This is done only over a wallet the service
has just set aside: a data directory with no wallet looks through LND's
payments from the first, and a wallet holding coins without its log refuses
to start (above). The setting aside is recorded in `lightning.set-aside`
in the data directory, written and synced before the rename and naming
where the wallet goes, and removed only once the new log's cursor is
synced. A start stopped in between (LND unreachable, say) leaves the
record, and the next start writes the cursor; one stopped before the rename
leaves the wallet in place, which is set aside again. The record is taken
up only while it names a directory that is there and the new log has no
cursor (one that has took it already, and the record is dropped), so it
lets no later log skip LND's payments. The data directory's lock (`lightning.lock`) is
held for as long as the service runs, so a second start, of a newer binary say,
cannot set the running wallet aside. The wallet's courier is `[lightning]
courier` when set, otherwise the network's: the one the standing request
names, refunds go through and its mailbox is pulled at.

**Lightning node.** `[lightning.lnd]` names the LND REST node that pays:
`endpoint`, `macaroon_file`, optional `tls_cert`, and `fee_limit_sats`
(default 10), the largest routing fee a payer can reserve for one payment: each payment is sent under the smaller of this and its coin's cap. `[lightning] network` names its
network: `signet` or `regtest`. Bitcoin mainnet (`bitcoin`) is refused at
startup until launch: this is unaudited software for test funds only, and
the service pays on preconfirmation, so a receipted sigil that then fails to
land (it expires unpublished) would leave real sats paid for a coin never
credited, which nothing reconciles. HTTPS is required except on loopback (an SSH tunnel, say);
the macaroon is read from its file and never logged or returned by the API.
Startup checks LND's identity, network and sync state; on Mutinynet
(`da = "mutinynet"` with `network = "signet"`), LND's tip is also checked
against the DA backend's block at the same height, which tells Mutinynet from
other signets. Use a dedicated node with funded channels and retain its
payment history: after a lost answer or a restart the service looks a
payment up by its hash, so deleting LND's payment database is unsafe. LND
and its Bitcoin Core backend may run on a server or VPS; neither requires a
Mac instance.

The Rust TLS client requires an end-entity server certificate (`CA:FALSE`)
whose subject alternative names cover the endpoint hostname or IP. LND's
default generated certificate is marked `CA:TRUE` and is rejected with
`CaUsedAsEndEntity`. Install a server certificate and matching private key
in LND, signed by a private CA, and point `[lightning.lnd] tls_cert` at that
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
Core still validates Mutinynet's actual chain, and the Lightning payout service
independently compares a block with its DA backend at startup.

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
It does not hardcode an outbound channel for payouts, whose routes use the LND
node's available Mutinynet channels.

Keep the full Core block history available for this stock-LND custom-signet
setup. Its [pruned-block fallback inherits LND's chain parameters](https://github.com/btcsuite/btcwallet/blob/245ce39ba343/chain/bitcoind_conn.go#L177)
and [uses them for P2P connections](https://github.com/btcsuite/btcwallet/blob/245ce39ba343/chain/pruned_block_dispatcher.go#L461).
With generic Signet magic, those connections cannot retrieve Mutinynet blocks
that Core has already pruned. Normal RPC/ZMQ operation does not establish
that historical recovery will work.

**Lightning addresses.** What the service fetches from a Lightning address's
LNURL-pay service, for `GET /address/{address}` and for each payment
attempt, is confined (`crates/node/src/lnurl.rs`), so it cannot reach
anything but a public LNURL-pay service: HTTPS on the default port, a domain
name with a letters-only last label (never an IP literal) whose addresses are
all public (a name resolving to any loopback, private, link-local, shared,
reserved or documentation address is refused outright; an IPv6 address must
be global unicast, `2000::/3` outside its special-purpose blocks, so
site-local and unique-local are refused too; and the connection uses the
addresses checked), no redirects or proxies, the pay request only at
`/.well-known/lnurlp/{name}` and its callback only on that domain or a
subdomain of it, bodies up to 64 KiB and 10 s timeouts. The service's own
LUD-06 `reason` is passed on, control characters removed, at most 200
characters. Anyone can still make the service send those GETs to such a
service; `GET /address/{address}` is not rate-limited.

## Names

With `[names] enable = true`, `glass faucet` also serves the names service
under `/names` on its public address ([names and tips](docs/wallet.md#names-and-tips)):
a registrar binding X accounts to wallets' name keys (`H(0x19 ‖ seed ‖
account)`, one per X account, apart
from every address key)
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

**One network.** The service serves the faucet's network alone, named by its
identity (`NetworkId`, [consensus](docs/consensus.md)) as 64 hex digits: its
names' bundles are that network's addresses and its escrow accounts hold that
network's coins. `GET /names/status` names it (`network`), and a wallet refuses
a status naming another network than its own. Every signed call, and the
unsigned `lookup`, `key`, `escrow` and `escrow/account`, names the caller's
network in its body (`network`, the wallet's identity in hex): one naming any
other, or none, is refused `409 network` before anything else of it is read —
no code spent, nothing bound, uploaded or claimed, no bundle taken, no escrow
secret read. Each network's registry is kept in a directory of its own under
`[names] data_dir`, named by the network's identity in hex: a network started
over starts its names service afresh there, and the earlier network's
directory stays as it was (its escrowed tips' senders take them back with
their own copies). The registry also records the network it was made for: one
of another network found where this network's is kept, or one that names
none, is refused at start-up, nothing in it changed, until it is moved aside.

**Signed calls** carry `{ handle, key, time, network, signature }` beside
their own fields: `signature` is BIP340 by the name key over
`H(0x18 ‖ network ‖ statement)` (`glass_core::names::names_message`),
`network` the 32-byte identity of the network the call is signed for (the
signing wallet's, which the body's `network` names in hex), `statement` the
UTF-8 line `glass-names/1 <purpose> <handle> <time>` followed by
` <argument>` for each of the call's arguments
(`glass_wallet::names::statement`). The service verifies the signature for its
own network, whatever the body names, so a call signed for one network never
verifies on another. `time` is Unix seconds within 300 s of the service's
clock. The key must be the one bound to `handle`: `409 network` (the body
names another network), `401 signature` (bad or stale, or signed for another
network than the one named), `404 not_registered`, `403 key` —
except for `tips` and `received`, which a key the handle was bound to before
may also make for the payouts of its own claims.
`register` is signed as the handle `-`, since the account is not bound yet,
and the key that signs it is the one bound; `issued` too, since it names no
handle; and `tips` and `received` may be, to reach the signing key's own
payouts under every handle.

| Route | Returns |
|---|---|
| `GET /names/status` | `{ network, courier, escrow_days, max_bundles, login }`: the network the service serves (its identity, hex; a wallet of another refuses the status, so it tips, escrows and signs in through no other network's service), the service's courier (an escrow payment's request names it, and a claim's request must), how many days after the service took it an escrowed tip never claimed can be claimed, the most unused pairwise bundles kept for a name (default 50), and the sign-in path relative to `/names/` (`login/x`). |
| `GET /names/login/x` | Starts an X sign-in through the faucet's X login (`[faucet.x]`) and its registered callback `/callback/x`, with the faucet's PKCE, `state` and `glass_faucet_state` cookie, so the callback finishes only in the browser that started it: `303` to X. It names no key and binds nothing, so a start from another site or a link in a message is harmless. Kept apart from campaign sign-ins: no campaign rule (`created_before`, enrolment limits, campaign days) applies, and no enrolment is made or spent. The callback reads the account's numeric id and handle and ends in `303` to `[names] app` (default `[faucet] app`) with the fragment (after `#`, replacing any the app's address has, so it never reaches the app's server) `names=signed_in&code=<code>&handle=<handle lowercased>&id=<the account's numeric X id>`, `code` a fresh one-time code (128 random bits, base64url, held in memory for ten minutes, at most 10 000 at once, with the account's display name from X's user info), or `names=` `expired`, `denied` or `failed`. Its `state` begins `names.` (a campaign sign-in's never has a `.`), so a callback that finds no login for it — the cookie expired or another browser's, or the login used, expired or dropped — still goes back to `[names] app` with `names=expired`, never to `[faucet] app`; the prefix chooses only between those two configured addresses, and grants nothing. `GET /names/login/x?cli=1` (what `glass wallet name login-url` prints) starts the same sign-in for the CLI: the login records the mark as it starts, and its callback answers `200` with a result page of the service's own instead of the `303` (`Content-Type: text/html; charset=utf-8`, `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'`; no script, style or external resource, every value HTML-escaped). Signed in, it shows the handle and the command `glass wallet name register --code <code> --id <X id> --service <origin>`, `<origin>` that of `[faucet] url`, under which the faucet serves the names service, so the code is in the page's body and in no address; otherwise it says the sign-in expired, was denied or failed and that nothing was bound. Its `state` begins `names.cli.`, so one whose login is gone still ends at such a page, with no code; a state rewritten at the callback to add or drop the mark names no login, so the mark cannot be changed once X has been reached. A new code drops every code still outstanding for the same account or the same handle: the newer sign-in supersedes what they said. Before the code is handed out, the sign-in suspends, written to the registry first, every binding it shows stale (another account registered under its handle, and its own account's registration under another handle): lookups and `/names/key` then answer those handles `404 not_registered` until an account registers a code for them; a sign-in whose suspension cannot be saved ends in `names=failed`, and the service then answers those bindings `503 storage` wherever the handle resolves to them (lookups, `/names/key`, calls signed as the handle) until a later save holds the suspension; held in memory only, a restart serves what was last saved until the new owner signs in again. |
| `POST /names/register` | Signed `register` (handle `-`), arguments the code, `true`/`false` and the account's X id; body adds `{ code, replace, user_id }`. Binds the account the code names to the key that signed: `200 { outcome, account }`, `outcome` `registered` (new, or already this key's; a renamed account's name moves to its new handle) or `rekeyed` (bound to another key before and `replace: true`: replaced, the bundles that key signed dropped), `account` as `/names/account`. `409 account` when `user_id` is not the code's account (the wallet derived its key for another), and `409 bound` for an account bound to another key without `replace`, both leaving the code for a retry; `404 code` for a code unknown, used or older than ten minutes; `400 handle`. The code is spent once the binding is written. A handle now held by another account is taken from the record that held it. The account's display name from the sign-in replaces the one kept. |
| `POST /names/lookup` | Body `{ handle, network }`, unauthenticated; made by a sender's wallet only for a tip its user confirmed (`WalletService::take_handle`), not to show a handle; `network` the sender's (`409 network` for another, before any bundle is taken). `200 { handle, user_id, key, request, last_resort, name }`: the account's X id, its name key, its display name as the registering sign-in gave it (may be empty), and a bundle (a payment request on a fresh address of the wallet's, naming its courier and no amount, then a `.` and `key`'s signature over it, hex: `glass_wallet::names::sign_bundle`) that no other lookup is given, written out as used before the answer (one `used.bin` names already, which a registry behind `used.bin` may still hold, is passed over and dropped). The compatibility field `last_resort` is always false on success. `404 not_registered` for a handle no wallet has signed in with; `503 exhausted` for a registered handle with no unused pairwise bundle: the sender's wallet then tips into escrow (`POST /names/escrow` takes any handle, and the handle's registered wallet claims it), and a lookup after the recipient refills its pool takes a bundle again. `503 storage` for a binding a sign-in showed stale whose suspension is not saved yet, or when the taken bundle cannot be written out. `400 handle` for an invalid handle. |
| `POST /names/key` | Body `{ handle, network }`, unauthenticated; `409 network` as for a lookup. `200 { handle, user_id, key, name }`: who a registered handle names, taking no bundle: what a sender's wallet shows a handle by before a tip is confirmed (a lookup is made only for a confirmed tip), and how a sender that kept the bundle an earlier lookup gave it checks the handle still names that account and key. `404 not_registered`, `503 storage` (a binding a sign-in showed stale whose suspension is not saved yet), `400 handle`. |
| `POST /names/account` | Signed `account`. `200 { handle, user_id, unused, last_resort, max_bundles, issued }`, `unused` counts pairwise bundles outside `used.bin`. `last_resort` reports a reserved legacy bundle, which lookup never returns, `issued` the bound key's upload hint, `{ address, hint, couriers }`: the highest address its uploads named, under any account, that address's hint, and, for each courier those uploads named, newest first, at most 4 (`glass_wallet::names::ISSUED_COURIERS`), the last bundle uploaded naming it, as uploaded (a request signed by the key), or null before its first upload. |
| `POST /names/issued` | Signed `issued` as the handle `-`, no arguments (`400 handle` for any other handle). `200 { issued }`: the upload hint the service keeps for the key that signed, as `/names/account` names the bound key's, or null for none. Hints are kept by name key, not under a handle or an account, so a rekey, the handle passing to another X account, or the key being bound under other accounts since leaves a key's hint readable by that key: a wallet restored from a keyfile or backup saved before its uploads takes up the addresses senders were given for it without knowing which handle it uploaded under, and pulls from the couriers `couriers` names in requests its own key signed (`WalletService::recover_issued`), where tips to those addresses were delivered whatever courier its configuration names now. At most 8 hints are kept per X account (`KEYS_KEPT`), each counted against the account its key last uploaded under, the one uploaded there longest ago dropped first. |
| `POST /names/bundles` | Signed `bundles` with arguments `pairwise`, each of `bundles`, `last_resort` and the `last_resort` request or `-`, `issued` and the hint or `-`, `previous` and an address or `-` (`glass_wallet::names::bundles_arguments`); body adds `{ bundles: [bundle], last_resort: bundle?, issued: hint?, previous: address? }`, each bundle a payment request with the name key's signature over it (`glass_wallet::names::sign_bundle`). `issued`, 8 hex digits (`400 hint` otherwise, or if absent from an upload adding an address), is the upload's highest address's index, masked (`glass_wallet::Wallet::payout_hint`), which the service keeps for the signing key, whatever account it is uploaded under, with that address (the new `last_resort`'s if given, else the last of `bundles`) and the couriers the key's uploads named (this upload's, then those kept before, the last request naming each, at most 4), and returns in `/names/account` and `/names/issued` for a restored wallet to take up. `previous` is the address of the key's hint the wallet read (`/names/account`'s `issued`), or absent if it read none: the upload is refused `409 issued` unless that is still the key's hint. A wallet issues past the hint it read, so each upload taken names a higher address than the hint before it, and an upload delayed behind another copy's never moves the hint back: its sender reads the account again and uploads anew. A refused upload changes nothing here, so a wallet keeps the batch and uploads the same addresses again on a later top-up, as far as the key's hint shows none of them was taken since, except after `409 used`, which no upload of that batch can pass: the wallet retires the batch and uploads fresh addresses (`docs/wallet.md`, Names and tips). A request's own signature names who signed it, not its role; the call's signature names each one's role, so no one without the name key can upload a bundle in another role than its wallet gave it. Each request must be for this network, name a courier and no amount, and be signed by the handle's bound key (`400 bundle`); an address serves in one role only, once: none may be one ever handed out (by any name) or held already in either role by any name, nor be both a pairwise bundle and the last resort (`409 used`), and none repeated (`400 duplicate`); the unused bundles may not exceed `max_bundles` (`400 too_many`). Updated wallets omit `last_resort` or send null. Legacy uploads can still reserve a `last_resort` address for compatibility. Replacing that reservation records the old address as used. The service records every address it hands out as a pairwise bundle, and every last resort it replaces, in `used.bin` beside the registry (32 bytes each, appended and synced before the registry write that hands it out; an append cut short is cut back to the last whole record before the next), for as long as its data directory lives; every registry write names how many records `used.bin` held then and their SHA-256, and a `used.bin` that does not start with them is refused at start-up. An address `used.bin` names is never handed out again, nor taken again as the last resort. All or nothing. `200` the account as `/names/account`. |
| `POST /names/escrow` | Body `{ handle, secret, proof, network }` (`409 network` for another network than the service's, before the secret is read): the 32-hex-digit gift secret of the escrow account one tip to `handle` was paid to, and that tip's coin proof, encoded as a courier handoff carries it. Every tip into escrow pays an account of its own, once. The service credits the proof to its own copy of the account (a keyfile under `[names] data_dir`), verifying it as the account verifies any coin proof, and takes the account on only once it is credited: `200 { address, expires_at, new }`, the expiry `escrow_days` from now, kept with the account: it is the deadline the service honours for it from then on, whatever `escrow_days` is later set to, and an upload made again is answered with it. `new` is false for an account it holds already with this coin (an upload made again, its answer lost), whatever has become of it since. `503 retry` when the proof cannot be credited yet (the service's proof services lag behind the tip, or are out of reach): nothing is kept, and the sender uploads again. `400 proof` for a proof that does not parse or verify, or is another account's; `409 funded` for an account held with another coin; `410 spent` for an account whose key is spent (taken back, or swept and acknowledged); `410 taken_back`; `409 handle` for an account held for another handle; `429 full` past `[names] max_escrows_per_handle` held for the handle, or `max_escrows` held or claimed and not yet acknowledged in all (the sender keeps its tip and proof, and uploads later or takes the tip back at its expiry); `400 secret`; `503 storage`. A wallet counts a tip handed over only on `200`. |
| `POST /names/tips` | Signed `tips` with one argument, the escrow the page starts after or `-` for the first page (`glass_wallet::names::tips_arguments`); body adds `{ after }` (absent, null or `-` for the first page; any other than the signed one is `401 signature`). `200 { tips: [{ escrow, amount, tipped_at, expires_at, state, payout }], next }`: one page of the escrowed tips held for the handle, in the order of their escrow addresses, those after `after`: at most 100 (`TIPS_PAGE`), ending before a tip that would take the page past 1 MiB (`TIPS_PAGE_BYTES`; a page names at least one, and a tip that alone would is listed with its payout's `handoff` null), `next` the last escrow on the page while more follow, else null; a wallet reads the pages in turn, so no number of tips makes an answer larger than the 4 MiB it reads. One account per tip, as the service's book and its copy of the account hold it — a listing looks nothing up, so it is answered at once however slow the proof services are — `amount` the tip, `tipped_at` when the service took it, `expires_at` the deadline it quoted then, `state` `waiting`, `expired` (never claimed and past `expires_at`: not swept, its sender takes it back), `taken_back` (its key spent by the sender's copy, as a claim found it: one taken back that no claim has tried since is listed `waiting`, and its claim is `410 taken_back`) or `claimed`. Tips not claimed are listed to the key the handle is bound to; a claimed one only to the key that claimed it, any other key never seeing it, with its `payout`: `{ to, amount, coin, handoff, hint }`: the address (hex) the sweep pays, its amount, its coin identifier (hex), its handoff as a courier carries it — the coin pending its sigil while the publisher's receipt is held, its whole proof once the service's copy has ratcheted on it (its poll does, every 15 s), `null` before the sweep is signed — and the claim's `hint`. A claimed tip is listed, with its payout, until that key acknowledges it (`received`), however long that takes; a taken-back one for a week, an expired one for a week past its expiry. A key the handle was bound to before, which claimed some of its tips, is listed those alone, so a listing grows only with the caller's own unacknowledged payouts. A listing never waits for the claims and the poll working on escrow accounts: a claim is verified and recorded in one step under the book's lock, which the listing reads under, so a claim verified before a listing shows there, claimed. The caller is admitted under that same hold of the lock (and so is a `received` call), so a rekey can come neither between the binding a key is admitted by and what it is shown, nor between that and what it drops. Signed as the handle `-` (as `/names/issued` is), the call is the key's own, across every handle and whatever each is bound to: it lists only the tips the signing key claimed whose payouts it has not acknowledged, under any handle, in the same pages, each naming its `handle` (present only in such a listing), and is never refused for the binding: a wallet restored where it knows none of its handles finds what it is owed by its name key alone (`WalletService::collect_owed`). |
| `POST /names/claim` | Signed `claim` with arguments `escrow`, `request` and `hint`; body adds `{ escrow, request, hint }`, `hint` 8 hex digits the service keeps with the claim and lists with its payout unread (the claimer's index of the request's address, masked under `H(0x1a ‖ seed ‖ address)`, so a wallet restored from an earlier keyfile finds the address; `400 hint` otherwise), `request` a payment request of the claimer's naming no amount and exactly the service's courier (`GET /names/status`): the sweep's coin is delivered to the courier the request names too, from the claim and from the poll's retries, so no other host is contacted on a claimant's word, as with the faucet's payouts. The service records the claim (the request's address and the key that signed it) before it signs the sweep, sweeps the account's coin to it once, and answers once the publisher's receipt is held: `200 { amount, handoff }`, `handoff` as the listing's `payout` carries it. The same claim made again (its answer lost) is answered again; any other claim of a claimed account is `409 claimed`. `404 escrow` (not one held for this handle), `410 expired` (never claimed, past its expiry), `410 taken_back` (the sender's take-back landed first: nothing is paid), `400 request`, `502 failed` (the sweep failed: if it was signed the poll finishes it to this claim, else the account is held again), `503 storage`. Whatever the answer, or none, the listing shows what came of the claim: the account waiting, or claimed with its payout to this key, or closed. Its timeout is two minutes: past it the answer is a `503` with no body, and a sweep already signed is finished by the poll. `400`, `401`, `403`, `404`, `409 claimed` and `410` are given before anything of the claim is kept, or once its sweep can no longer land (`410 taken_back`), so a wallet may name the request's address in another claim; `502 failed` and `503 storage` may come after the claim was recorded, so after those, or no answer, a wallet names that address in no other claim. |
| `POST /names/received` | Signed `received` with the escrows as arguments; body adds `{ escrows }` (at most 1 000, `glass_wallet::names::MAX_RECEIVED`, else `400 too_many`; a wallet acknowledges in batches of at most that, a page of the listing at a time). The payouts of those escrows the signing key claimed are credited: the service drops their records and keyfiles. Signed as the handle `-`, it drops those the key claimed under any handle, as a `-` listing showed them. `200 { dropped }`; escrows not held, or claimed by another key, are passed over. A wallet sends it only once a payout's coin is credited and saved and, where it keeps a backup at a backup courier, a backup holding the credit is uploaded (the record dropped carries the claim's hint, which a wallet restored from an older backup finds the payout's address by; a backup refused as too large holds it back as any failed upload does, so such a wallet's payouts stay listed, [status](docs/status.md)), and counts a payout settled only on this `200`: until then the service still lists it (and counts its escrow against `max_escrows`), and the wallet's next collection backs up and acknowledges it again (`PayoutState::Credited { acknowledged: false }`, with `awaiting_backup` when the upload failed). |
| `GET /names/profile/<handle>` | Unauthenticated, off unless `[names] profiles` is set. The X account's preview, for a sender to see whose handle they are tipping: `200 { handle, name, picture }`, `handle` in X's own case, `name` its display name (HTML entities decoded, control, invisible and direction-changing characters removed as from a registered name (the zero-width joiner and non-joiner only at its start and end), at most 64 characters, may be empty), `picture` whether `/names/profile/<handle>/picture` serves one. `404 not_found` when X answers the profile page `404` (no such account); `503 unavailable` when the lookup is off, X is out of reach or answers anything else (a redirect, a rate limit), the page has no `og:title` reading `Name (@handle) on X` for this handle, or the service's outbound cap is spent; `400 handle` before any request for anything but 1 to 15 letters, digits or `_` (one leading `@` dropped). Nothing here is an X API: the service fetches `<profiles>/<handle>` itself (one GET, no cookies, no redirect followed, a 10 s deadline, at most 1 MiB read, User-Agent `glass-names-link-preview/1 (…)`) and reads the link-preview tags X serves logged out, `og:title` (the last `(@handle) on X`, so a name may hold parentheses) and `og:image`. Those tags are no contract: X may change or withhold them, and the lookup then answers `unavailable`. A name and a picture prove nothing about who holds the handle; the handle stays the identity a tip pays. The service sees which handle is looked up, as it does for every tip. Answers are held in memory only, never written: a found account (name, handle, picture bytes) for 24 h, `not_found` for 10 min, `unavailable` for 30 s; at most 2 000 handles, the oldest dropped first. Callers asking for one handle at once share one fetch, and the service fetches at most 30 profile pages a minute across all callers (answers it holds do not count): past that, `unavailable`. |
| `GET /names/profile/<handle>/picture` | The picture of a found account (as above, from the same cache or one lookup), relayed so a browser never reaches X: the bytes as X served them, with their `Content-Type`, `Cache-Control: public, max-age=86400`, `X-Content-Type-Options: nosniff` and `Content-Security-Policy: default-src 'none'`. It is fetched with the page, once per lookup, only from `og:image` over https on the host `pbs.twimg.com` exactly (or, against a `profiles` base other than `x.com`, such as a test's stub, that base's own scheme, host and port), following no redirect, at most 512 KiB, and only as `image/jpeg`, `image/png`, `image/gif` or `image/webp` (never SVG); anything else leaves the account with no picture. `404 not_found` for no such account or none relayed, `503 unavailable` and `400 handle` as above. |
