# Protocol test vectors

The fixtures use public deterministic test inputs. Hex strings encode bytes.
The Rust tests rebuild the fixtures using the protocol's builders and compare
the results with the checked-in JSON. The tests run in the ordinary Rust CI
suite.

- [Ratchet vectors](ratchet-vectors.json) follow an L1-sequenced history from
  a configured genesis deposit through Send, Exclude, Prepare, publication,
  Disprove and Ratchet. Three entries share a nullifier and anchor. The
  first has an invalid MAC, the second is the account's sigil, and the third
  carries another valid MAC. The test uses the Mock relation checkers. A
  differently signed repeat of the second
  entry adds no occurrence. Its original prepare proof fails the landing
  check. The updated proof completes the coin and permits Ratchet after
  Disprove folds the preceding entry. The test refuses omitted entries, a
  valid tag offered as a disproof, wrong anchors and malformed or altered
  tags.
- [Signing vectors](validator-vectors.json) cover current validator root,
  block and receipt signatures, the L1 publisher's bundle and receipt,
  and the BIP340 bridge acknowledgement.
  The two sequencing modes use separate ledgers and their own receipt
  builders. The Rust test checks the encoded payloads and altered signatures
  against the application verifiers.
- [leanXMSS primitive vectors](leanxmss-primitive-vectors.json) retain the
  height-32 signed-message tuples from [design PR #318](https://github.com/idealgroup/shielded_csv/pull/318),
  including the final one-time leaf. These tuples pin primitive verification
  over their original message digests. The signing fixture above pins the
  current application preimages.

## Regeneration

Run from the repository root with the pinned Rust toolchain.

```sh
GLASS_RATCHET_VECTOR_OUTPUT="$PWD/docs/spec/ratchet-vectors.json" \
  cargo test --locked -p glass-core claim::sigil::ratchet_vectors::deployed_ratchet_vectors -- --exact
GLASS_VALIDATOR_VECTOR_OUTPUT="$PWD/docs/spec/validator-vectors.json" \
  cargo test --locked -p glass-core validator::vectors::deployed_signing_vectors -- --exact
cargo test --locked -p glass-core
```

Use the output variables only for regeneration. Inspect the differences and run
the tests again with the variables unset to compare the builders with the new
fixtures.

After a consensus version reset, regenerate the application vectors against
the release code. The version enters the network ID and genesis. Recheck the
derived account and anchor values, history and list roots, signing messages,
signatures and carrier encodings. The fixed-message leanXMSS tuples are the
primitive verification controls for this comparison.
