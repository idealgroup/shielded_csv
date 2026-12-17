---
name: shielded-csv-spec-review
description: Compare this implementation's relations, proof statements, or protocol formats with the checked-in Shielded CSV specification, or implement a specified relation change. Use for spec-conformance work.
---

# Review a protocol constraint

Read [relations](../../../docs/relations.md), [current gaps](../../../docs/status.md),
and the relevant section of the [specification](../../../docs/spec.md). Commands
run from the repo root.

1. Write the constraint in terms of inputs, claimed output, and what must remain
   equal. Distinguish the account anchor, latest ledger state, sigil anchor, and
   publication root. A proof endpoint chosen by a witness is not a trusted bound.
2. Trace it through `crates/core/src/relations`, `state/account`, and the wallet
   constructor/caller. For Ratchet, inspect the prepare statement it consumes
   plus the Exclude and publication checks before editing it.
3. Classify evidence: Rust witness assertions, hash/Merkle verification, external
   validator authentication, or the recursive PCD stub. The
   `AccountValidityProof` statement carries the complete output-state
   commitment and its ledger root, but `Account::verify` checks only the
   ledger root and three metadata fields; nothing cryptographically certifies
   the complete account state required by the spec. Do not claim otherwise.
4. For each claimed mismatch, give the local spec heading, source symbol, impact,
   and a small violating witness or existing regression. Label unresolved design
   choices and missing proof-system work separately.
5. For an implementation change, test a valid transition and a violating witness
   whose rejection demonstrates the constraint. Run
   `cargo test --locked -p shielded-csv-core relations::` and
   `cargo test --locked -p shielded-csv-wallet a_wallet_satisfies_the_whole_relation_chain`.
   Update the owning guide and status when behavior changes.

A review should return a compact constraint → implementation → evidence table
and unresolved findings. For a fix, include format/compatibility effects and the
exact checks run. Successful assertion tests are not a cryptographic audit.
