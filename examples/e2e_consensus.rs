//! End-to-end account/balance demo: mint, send, and receive real coins.
//!
//! Balances and coin mechanics are real (checked arithmetic, ZKCoins-style coin
//! identifiers); the client-side validity proof is still stubbed. The coin
//! handoff from sender to receiver is manual here — over the wire it will go
//! through the publisher / web wallets.

use rand::{RngExt, rngs::StdRng};
use shielded_csv::{
    resource::{
        id::{ID, IDSeed},
        value::Value,
    },
    state::{account::AccountState, ledger::Ledger},
};

fn account(rng: &mut StdRng, ledger: &Ledger) -> AccountState {
    let seed = IDSeed::random(rng);
    let privkey = seed.derive_privkey();
    let id = ID {
        randomness: seed,
        genesis_block_height: ledger.height(),
    };
    let blind: u128 = rng.random();
    AccountState::new(id, privkey, blind, ledger.accumulator())
}

fn main() {
    let mut rng: StdRng = rand::make_rng();
    let ledger = Ledger::new();

    let mut alice = account(&mut rng, &ledger);
    let mut bob = account(&mut rng, &ledger);

    // Mint $10 to Alice out of thin air (bootstrap — no bridge yet).
    alice.mint(Value(10)).expect("mint");
    assert_eq!(alice.balance(), Value(10));

    // Alice sends $3 to Bob: her balance is debited and a coin is produced.
    let coin = alice.send(bob.owner(), Value(3)).expect("send");
    assert_eq!(alice.balance(), Value(7));

    // Bob receives the coin (manual handoff for now): his balance is credited.
    bob.receive(&coin).expect("receive");
    assert_eq!(bob.balance(), Value(3));

    // Receiving the same coin twice, or a coin for someone else, is rejected.
    assert!(bob.receive(&coin).is_err());
    assert!(alice.receive(&coin).is_err());

    // Overspending is rejected: Alice only has $7 left.
    assert!(alice.send(bob.owner(), Value(100)).is_err());

    println!(
        "alice balance: {:?}, bob balance: {:?}",
        alice.balance(),
        bob.balance()
    );
}
