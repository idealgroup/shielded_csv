# Introduction

`shielded-csv` is an executable Rust sketch of a shielded value-transfer
protocol. It models private account state, transferable value notes, ledger
commitments, and a hardware-assisted preconfirmation path.

The project is intentionally small. It is best read as a protocol laboratory:
the types make relationships explicit, the examples demonstrate complete
flows, and the placeholder proof methods show where concrete cryptographic
systems would be inserted.

This book expands the short project README into a guided tour of the model.
It focuses on how the Rust modules fit together and what each proof object is
meant to represent.

## What This Book Is

This book is:

- a map of the current crate structure,
- an explanation of the core protocol concepts,
- a guide to the end-to-end examples,
- a list of the pieces that are still placeholders.

This book is not:

- a security proof,
- a production deployment guide,
- a complete specification of a cryptographic payment system.

The code currently uses simple stand-ins for signatures, commitments,
accumulators, and proof verification. Those stand-ins keep the state-transition
flow runnable while the protocol shape is still being explored.
