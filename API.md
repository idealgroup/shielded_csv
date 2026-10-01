# HTTP API

One service per config section, each on its own `addr` (defaults: publisher
`:8080`, vRPC `:8090`, archive `:8100`). `/status` is JSON; proof/root
endpoints return bincode `*Response` types (`crates/core/src/vrpc/mod.rs`,
`crates/core/src/archive/mod.rs`) that bundle the validator-signed root they verify
under — verify client-side with a pinned validator key. The one exception is
the consistency proof, which is hash-only between two roots the client
already holds and carries no signature. `{nullifier}`, `{anchor}`, `{from}`
and `{to}` are 64-char hex: a nullifier, or a history-MMR root the service
looks up in its own history.

## Publisher

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ pending, window_blocks }` |
| `POST /tx` | Submit a wire-encoded `Transaction`. `400` malformed/bad proof or signature; `409` spent in window or already queued; `422` anchor older than the ledger's last `A` roots, so no block would accept it; `503` anchor is a root this publisher has not seen yet (it may be behind the vRPC that signed it) — resend later. |

## vRPC

Window proofs within retention `B'`; same routes for pruned and full shapes.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ window_blocks, tip_height, validator }` |
| `GET /root` | `SignedRoot` |
| `GET /non-inclusion/{nullifier}` | Unspent *now* (window SMT), under the signed tip — fetched by `init` for the root the account's ID binds and by `receive` for the root the sender's anchor is attested against; `finalise` gets the same statement as the last tile of its lifetime range. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Tiled lifetime-uniqueness range from the account anchor root `{anchor}` to the tip — fetched by `finalise` with the wallet's own anchor; the response opens the anchor's newest block under that root and ends at the signed root's newest leaf. `404` if the anchor is not in the vRPC's history or an older hop is out of reach (use archive). |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | The same, ending at the root `{end}` and verifying under it — what a prover fetches after its sigil landed, to reach a root within `B` of the landing block; the signed root is `{end}`. |
| `GET /inclusion/{nullifier}` | Inclusion of the `(sigil, publisher)` tuple within the retained blocks — what `ratchet` takes up: the publication proof of the wallet's own sigil, served under the root the ledger had right after the sigil's block (the account's anchor); `404` past `B'` (use archive). Same response type and verification as the archive's. |
| `GET /consistency-roots/{from}/{to}` | History-MMR append-only proof between two roots — anchors a newer root to a trusted one; `404` if either root is not in the vRPC's history. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash }`: the DA transaction carrying the sigil with this nullifier, from the node's index of scanned publications — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed it (never scanned, or a DA layer without transactions, such as `memory`). |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the publications of the block whose commit produced the ledger root `{root}` — what `receive` looks up at the coin proof's anchor to link a received coin to the sender's publication. `404` if the node has not indexed it. |

## Archive

Full history, any gap. Standalone `Archive` or co-located `FullVrpc`.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ tip_height, validator }` |
| `GET /root` | `SignedRoot` |
| `GET /inclusion/{nullifier}` | Full-history inclusion of the *sigil* (ever accepted — finality). Two levels: a path from the leaf `H(nullifier ‖ cm(σ) ‖ sig ‖ e ‖ publisher)` (`e` the signature's BIP340 challenge) to its block's sigil-tree root, then the block's history leaf at its ordinal. Carries the account-state commitment, signature, and publisher the leaf is recomputed from, so it attests which transition landed, who published it, and in which block. The signed root is the one the ledger had right after that block, of which the block is the newest leaf — the root an account ratcheting on the sigil anchors at — however far the tip has moved since. The vRPC serves the same response within its retained blocks; the archive serves it over any gap. |
| `GET /non-inclusion-range/{nullifier}/{anchor}` | Range non-inclusion from the anchor root, any gap. |
| `GET /non-inclusion-range/{nullifier}/{anchor}/{end}` | Range non-inclusion from the anchor root ending at `{end}`, any gap. |
| `GET /consistency-roots/{from}/{to}` | History-MMR consistency between two roots, any gap. |
| `GET /publication/{nullifier}` | JSON `{ txid, height, block_hash }`: the DA transaction carrying the sigil with this nullifier, from the node's index of scanned publications — what `ratchet` records on a payment so a wallet can link it to a block explorer. `404` if the node has not indexed it (never scanned, or a DA layer without transactions, such as `memory`). |
| `GET /publications/{root}` | JSON `{ height, block_hash, txids }`: the publications of the block whose commit produced the ledger root `{root}` — what `receive` looks up at the coin proof's anchor to link a received coin to the sender's publication. `404` if the node has not indexed it. |
