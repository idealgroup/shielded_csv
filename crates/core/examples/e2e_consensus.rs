//! End-to-end account/balance demo: mint, send, and receive real coins.
//!
//! Balances and coin mechanics are real (checked arithmetic, real coin
//! identifiers); the client-side validity proof is still stubbed. The coin
//! handoff from sender to receiver is manual here — over the wire it will go
//! through the publisher / web wallets.

use glass_core::{
    ledger::StateRoot,
    resource::{
        id::{ID, IDSeed},
        value::Value,
    },
    state::account::Account,
};
use rand::{RngExt, rngs::StdRng};

fn account(rng: &mut StdRng) -> Account {
    // The account's identity and genesis key both derive from the seed *and*
    // the ledger accumulator it is created against, so the two are chosen
    // together.
    let ledger_state = StateRoot::empty();
    let id = ID {
        randomness: IDSeed::random(rng),
        ledger_accumulator: ledger_state.digest(),
    };
    let blind: u128 = rng.random();
    Account::new(id, blind, ledger_state)
}

fn main() {
    let mut rng: StdRng = rand::make_rng();

    let mut alice = account(&mut rng);
    let mut bob = account(&mut rng);

    // Mint $10 to Alice out of thin air (bootstrap — no bridge yet).
    alice.mint(Value(10)).expect("mint");
    assert_eq!(alice.balance(), Value(10));

    // Alice sends $3 to Bob: her balance is debited and a coin is produced.
    let coin = alice.send(bob.address(0), Value(3)).expect("send");
    assert_eq!(alice.balance(), Value(7));

    // Bob receives the coin (manual handoff for now, with no proof to time
    // it): his balance is credited.
    let coin = coin.sent(glass_core::ledger::StateRoot::empty());
    bob.receive(&coin, 1).expect("receive");
    assert_eq!(bob.balance(), Value(3));

    // Receiving the same coin twice, or a coin for someone else, is rejected.
    assert!(bob.receive(&coin, 1).is_err());
    assert!(alice.receive(&coin, 1).is_err());

    // Overspending is rejected: Alice only has $7 left.
    assert!(alice.send(bob.address(0), Value(100)).is_err());

    println!(
        "alice balance: {:?}, bob balance: {:?}",
        alice.balance(),
        bob.balance()
    );
}
