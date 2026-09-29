---
name: glass-spec-review
description: Compare Glass Coins relations, proof statements, or protocol formats with the checked-in specification, or implement a specified relation change. Use for spec-conformance work.
---

# Review a protocol constraint

Read [relations](../../../docs/relations.md), [current gaps](../../../docs/status.md),
and the relevant section of the [local spec](../../../docs/spec/glass-coins.md).
Check [snapshot provenance](../../../docs/spec/README.md) before calling it current
upstream guidance. Commands run from the repo root.

1. Write the constraint in terms of inputs, claimed output, and what must remain
   equal. Distinguish the account anchor, latest ledger state, sigil anchor, and
   publication root. A proof endpoint chosen by a witness is not a trusted bound.
2. Trace it through `crates/core/src/relations`, `state/account`, and the wallet
   constructor/caller. For Initialise/Ratchet, inspect the shared `check_advance`
   plus exclusion and publication checks before editing either relation.
3. Classify evidence: Rust witness assertions, hash/Merkle verification, external
   validator authentication, or the recursive PCD stub. `AccountValidityProof`
   currently exposes three fields; it does not cryptographically certify the
   complete account state required by the spec. Do not claim otherwise.
4. For each claimed mismatch, give the local spec heading, source symbol, impact,
   and a small violating witness or existing regression. Label unresolved design
   choices and missing proof-system work separately. Historical design notes do
   not override the protocol snapshot.
5. For an implementation change, test a valid transition and a violating witness
   whose rejection demonstrates the constraint. Run
   `cargo test --locked -p glass-core relations::` and
   `cargo test --locked -p glass-wallet a_wallet_satisfies_the_whole_relation_chain`.
   Update the owning guide and status when behavior changes.

A review should return a compact constraint → implementation → evidence table
and unresolved findings. For a fix, include format/compatibility effects and the
exact checks run. Successful assertion tests are not a cryptographic audit.
