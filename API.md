# HTTP API

One service per config section, each on its own `addr` (defaults: publisher
`:8080`, vRPC `:8090`, archive `:8100`). `/status` is JSON; proof/root
endpoints return bincode `*Response` types (`src/vrpc/mod.rs`,
`src/archive/mod.rs`) that bundle the validator-signed root — verify
client-side with a pinned validator key. `{nullifier}` = 64-char hex,
`{from}`/`{to}` = 1-based history-MMR leaf counts (one leaf per
nullifier-bearing block).

## Publisher

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ pending, window_blocks }` |
| `POST /tx` | Submit a wire-encoded `Transaction`. `400` malformed/bad proof or signature; `409` spent in window or already queued. |

## vRPC

Window proofs within retention `B'`; same routes for pruned and full shapes.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ window_blocks, tip_height, validator }` |
| `GET /root` | `SignedRoot` |
| `GET /non-inclusion/{nullifier}` | Unspent *now* (window SMT) — fetched by `send`. |
| `GET /non-inclusion/{nullifier}/{height}` | Non-inclusion as of a past nullifier-bearing block; `404` beyond `B'`. |
| `GET /non-inclusion-range/{nullifier}/{from}/{to}` | Tiled lifetime-uniqueness range — fetched by `send` with `{from}` = the wallet's own `key_anchor` (a `HistoryPoint` leaf count); `404` if out of reach (use archive). |
| `GET /inclusion/{nullifier}` | Window *membership* — `receive`/`confirm`'s "spend landed" check; `404` after expiry (use archive). |
| `GET /consistency/{from}/{to}` | History-MMR append-only proof — anchors a newer root to a trusted one. |

## Archive

Full history, any gap. Standalone `Archive` or co-located `FullVrpc`.

| Route | Returns |
|---|---|
| `GET /health` | `OK` |
| `GET /status` | `{ tip_height, validator }` |
| `GET /root` | `SignedRoot` |
| `GET /inclusion/{nullifier}` | Full-history inclusion of the *sigil* (ever accepted — finality). Two levels: a path from the leaf `H(nullifier ‖ cm(σ) ‖ sig ‖ publisher)` to its block's sigil-tree root, then the block's history leaf at its ordinal. Carries the account-state commitment, signature, and publisher the leaf is recomputed from, so it attests which transition landed, who published it, and in which block. The vRPC's `/inclusion` instead answers current-window membership of the bare nullifier. |
| `GET /non-inclusion/{nullifier}/{height}` | Historical window non-inclusion, any gap. |
| `GET /non-inclusion-range/{nullifier}/{from}/{to}` | Range non-inclusion, any gap. |
| `GET /consistency/{from}/{to}` | History-MMR consistency, any gap. |
