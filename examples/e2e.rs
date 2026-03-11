//! E2E flow: Alice sending $5 to Bob

use rand::rngs::StdRng;
use shielded_csv::{
    account::{Account, ID},
    ledger::Ledger,
    resource::Resource,
    state::State,
};

fn main() {
    let mut rng: StdRng = rand::make_rng();
    let amount = 5.into();

    // New ledger
    let mut ledger = Ledger::new();

    // Alice ID
    let alice = ID::random(&mut rng);
    // Bob ID
    let bob = ID::random(&mut rng);

    // Alice's initial account state
    let mut sigma_alice = Account::random(alice, &mut rng);
    // Seed Alice account with $5
    sigma_alice.mint(amount);

    // Bob's initial account state
    let mut sigma_bob = Account::random(bob, &mut rng);

    // 1. Alice creates claim Y
    // - update σ_A.balance -= val
    let y_value = sigma_alice.spend_value(amount);
    // - create note Y { value: val, owner: Bob, salt: u64 }
    let y = y_value.create_claim(&sigma_alice, &bob);

    // Add Y to σ_A.outgoing_notes
    sigma_alice.add_outgoing_note(y);

    // 2. Alice creates claim σ'_A
    let mut sigma2_alice = sigma_alice.new_privkey(&mut rng);
    //  - sign σ'_A with σ_A.pubkey
    let sigma_alice_tachygram = alice.create_claim(&sigma_alice, &sigma2_alice);

    // 3. Ledger in state ω_ledger receives σ'_A.tachygram with ledger_state ω,
    //    where σ'_A.ledger_state = ω
    //     - ledger.check_claim(σ'_A)
    //         - check σ'_A has a valid signature
    //         - check ω < ω_ledger, i.e. σ'_A commits to an earlier ledger state
    //           that is not from a different fork
    ledger.check_claim(&sigma_alice_tachygram);
    // - update ω_ledger = ω'
    ledger.add_tachygram(sigma_alice_tachygram);

    // 4. Construct uniqueness proof for σ'_A in ledger state ω'
    //     - ω'.prove_uniqueness(σ'_A)
    //         - exists σ^{old}_A.P signature over σ_A at time t_0
    //         - exists σ_A.P signature over σ'_A at time t_1
    //         - σ_A.P non-inclusion proof in ledger between t_0, t_1
    //         - output σ'_A.uniqueness_proof

    // 5. Alice updates σ'_A.ledger_state to ω'
    sigma2_alice.ledger_state = ledger.accumulator();

    // 6. Construct validity proof for σ'_A
    //     - pub input: ω'
    //     - σ'_A.prove_validity(ω')
    //         - σ'_A.uniqueness_proof in ledger state ω'
    //         - σ'_A is valid state transition from σ_A
    //     - output σ'_A.validity_proof

    // 7. Construct validity proof for Y
    //     - σ'_A.prove_validity(Y)
    //         - verify σ'_A.validity_proof
    //         - check that note Y exists in state σ'_A
    //         - attach σ'_A.ledger_state (ω') to note Y

    // 8. Bob receives note Y with ledger state ω'
    //     - σ_B.check_claim(Y)
    //         - verify Y.validity_proof
    //         - Bob is receiver of Y

    // 9. Construct uniqueness proof for Y
    //     - σ_B.prove_uniqueness(Y): non-inclusion of Y in Bob state σ_B
    let y_uniqueness_proof = sigma_bob.prove_uniqueness(&y);

    // 10. Bob updates state
    //     - verify σ_B.prove_uniqueness(Y)
    //     - update account.ledger_state
    //         - if ω' <= account.ledger_state then nothing
    //         - else ω' > account.ledger_state then update account.ledger_state to ω'
    //     - update σ_B.balance += Y.value
    //     - add Y to σ_B.incoming_notes
    //     - output σ'_B
}

/*
    - account has accumulator of notes, ledger has accumulator of id's?

    resource.prove_local_validity(state)
    resource.prove_uniqueness(state)
    resource.verify_local_validity(state)
    resource.verify_uniqueness(state)

    1. check resource semantics i.e. well formation
        - account checks that note is addressed to recipient
        - ledger checks that nullifier is addressed to ledger
    2. check non-inclusion
        - account checks note has not been received before
        - ledger checks nullifier has not appeared before


*/
