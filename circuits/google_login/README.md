# google_login

The circuit of the faucet's private Google sign-in: a proof that the prover
holds an ID token Google signed for the faucet's OAuth client and nonce,
showing only a nullifier of the account. [The faucet](../../docs/wallet.md#faucet)
describes the flow, what it hides and what it rests on; none of it is audited.

- `src/main.nr`: the circuit, over [noir-jwt](https://github.com/zkemail/noir-jwt) v0.5.1.
- `google_login.json`: the compiled circuit (ABI and bytecode), checked in so
  the prover in the browser and the verifier ([`private-login/`](../../private-login))
  use the same one. `build.sh` rebuilds it with nargo 1.0.0-beta.16
  (`noirup -v 1.0.0-beta.16`); noir-jwt v0.5.1 does not compile on Noir 1.0.0.
  The compiler's "not sufficiently constrained" warnings come from noir-jwt's
  claim extraction.

Public values, in order: the RSA modulus in 18 limbs of 120 bits (least
significant first), `aud` as 80 bytes and its length, `nonce` as 44 bytes and
its length, and the nullifier: 145 field elements. A change to them is a
change to `crates/cli/src/faucet/private_google.rs` and
`private-login/inputs.mjs` too, and to the fixture their tests share.
