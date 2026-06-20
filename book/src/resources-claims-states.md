# Resources, Claims, and States

The crate is organized around three traits:

```rust
pub trait Resource {
    type Claim: Claim;
    type State: State;
    type Owner;
}

pub trait Claim {
    type Resource: Resource;
    type State: State;
    type InclusionProof;
    type UniquenessProof;
    type UniquenessProofAux;
    type ValidityProof;
    type SerialNumber;
}

pub trait State {
    type Genesis;
    type GenesisClaim;
    type Claim: Claim;
    type ValidityProof;
}
```

These traits describe a small protocol grammar:

- a resource is the conserved object,
- a claim is an attempt to use or move that resource,
- a state is where claims are recorded, and can be proven (in)valid against.

## Resources

The current resources are:

- `Value`, used by value-bearing notes,
- `ID`, used by tachygrams to preserve a persistent account identity across
  private account-state transitions.

## Claims

The current claims are:

- `Note`, a value-transfer claim,
- `Tachygram`, an ID-transfer claim.

Each claim defines the proof types needed to accept it. For example, notes
need validity, inclusion, and uniqueness proofs. Tachygrams need a signature,
well-formation proof, inclusion proof, and non-inclusion proof.

## States

The current states are:

- `AccountState`, which accepts notes,
- `Ledger`, which accepts tachygrams,
- `Hardware`, which accepts tachygrams and emits hardware-backed state
  transition proofs.

Each state has a `genesis` transition, an `update` transition, and methods for
proving claim inclusion and uniqueness.
