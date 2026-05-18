# Running the Examples

The examples are the best executable documentation for the crate.

Build and test the project:

```sh
cargo test
```

Run the online consensus flow:

```sh
cargo run --example e2e_consensus
```

Run the hybrid hardware flow:

```sh
cargo run --example e2e_hybrid
```

The examples are assertion-driven and do not print output. If they complete
successfully, the modeled transitions accepted their current placeholder proof
checks.

## Online Consensus Example

`examples/e2e_consensus.rs` demonstrates:

1. ledger creation,
2. Alice and Bob account initialization,
3. minting value to Alice,
4. Alice spending a note to Bob,
5. Alice submitting and finalizing her tachygram,
6. Bob receiving the note using Alice's finalized state proof.

## Hybrid Hardware Example

`examples/e2e_hybrid.rs` demonstrates:

1. the same account and note setup as the online flow,
2. Alice signing her account-state transition with hardware,
3. Bob accepting an unfinalized payment using a hardware proof,
4. Bob storing unfinalized note data,
5. Bob submitting tachygrams to the ledger,
6. Bob updating the received note with Alice's finalized proof.

## Building the Book

If `mdbook` is installed, build this book with:

```sh
mdbook build
```

The rendered HTML is written to `book/html`.
