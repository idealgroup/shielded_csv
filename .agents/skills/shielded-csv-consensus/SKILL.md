---
name: shielded-csv-consensus
description: Change or debug Shielded CSV ledger ingestion, accumulator proofs, retention, persistence, or publisher validation. Use for consensus and proof-service work.
---

# Consensus changes

Read the relevant section of [consensus](../../../docs/consensus.md), then the
corresponding implementation and callers. For canonical encoding changes, also
read [protocol formats](../../../docs/protocol.md). Commands run from the repo root.

1. Locate the boundary: `Ledger::ingest_block` owns acceptance;
   `Ledger::nullifier_is_spent` and `anchor_is_fresh` are shared with publisher
   admission. A publisher-only fix may leave DA ingest inconsistent.
2. Identify which commitment or proof changes. `StateRoot` is the history
   tree's root bound to its count; each block leaf commits its height, the
   post-block window root, and the sigil tree root. Distinguish DA height from the history ordinal (genesis is zero).
3. Preserve the caller's `B`, account anchor, and authenticated proof endpoints.
   `A` controls sigil freshness, `B` controls uniqueness, and retention controls
   serving reach. A server's retention or archival shape must not change consensus.
4. Select an existing regression near the affected invariant and add the failing
   boundary case: expiry at `j + B`, empty blocks, wrong ordinal/root, gaps in
   a range, or reopen/crash recovery. Reuse core `testing` fixtures. For storage
   changes, exercise reopen and incompatible format rejection.
5. Run `cargo test --locked -p shielded-csv-core ledger::`; for publisher or
   service changes also run `cargo test --locked -p shielded-csv-node` and the
   relevant CLI integration test from [Contributing](../../../CONTRIBUTING.md).

Report the changed invariant, negative case, commands and compatibility impact.
Hash vectors or a local proof test establish that specific behavior; the
[PCD and validator limitations](../../../docs/status.md) still apply.
