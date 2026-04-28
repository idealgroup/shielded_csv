//! No "fully offline mode", assume online checkpointing at regular intervals
//! Offline accounts have the same format i.e. they still produce tachygrams
//!
//! Recipient records tachygrams of senders and finalises sender accounts when
//! he checkpoints
//! - RLN on repeat ephemeral keys? encrypt identity using that? one-time pad
//!   - consensus maintains and updates revocation list
//! - extreme example: checkpoint every single tx to detect double-spends
//! - chain of tachygrams grows in the number of hops, natural limit to length
//!   of offline hops?
//! - need to collect revocation list version with each hop
//!   - receiver can reject payment originating from really old versions of
//!     revocation lists
//!   - age of revocation list only matters for offline receivers; after payment
//!     is finalised the receiver is assured of no double-spend
//!
//! Security invariants:
//! - faulty hardware should be "caught" in checkpoint and not finalised
//!     - any offline double-spend must also reuse ephemeral pubkey, sufficient
//!       to just detect this, i.e. hardware pubkey can remain private
//! - receiver sets maximum offline interval that they consider acceptable

use rand::{RngExt, rngs::StdRng};
use shielded_csv::{
    claim::{
        note::{self, Note, SerialNumber},
        tachygram::Tachygram,
    },
    resource::{
        id::{ID, IDSeed, PrivateKey},
        value::Value,
    },
    state::{
        State,
        account::{AccountState, GenesisAccount, StateTransitionProof},
        hardware::Hardware,
        ledger::Ledger,
    },
};

fn initialise_account(
    rng: &mut StdRng,
    seed: IDSeed,
    ledger: &mut Ledger,
) -> (AccountState, Tachygram, StateTransitionProof) {
    let privkey = seed.derive_privkey();

    // Alice's genesis account
    let genesis = GenesisAccount::from_seed(seed, rng);

    // Alice's genesis tachygram
    let genesis_commitment = {
        let blind = rng.random();
        genesis.commit(blind)
    };

    // Sign genesis account with privkey
    let (tachygram, sig) = privkey.sign_account_state(&genesis_commitment);

    // Submit tachygram to ledger
    ledger.update(&tachygram, &sig, &ledger.signature());

    // Initialise AliceID
    let id = ID {
        randomness: seed,
        genesis_block_height: ledger.height(),
    };

    // Initialise sigma_alice
    let sigma = AccountState {
        id: id,
        privkey: PrivateKey::random(rng),
        balance: Value::default(),
        incoming_notes: vec![],
        outgoing_notes: vec![],
        ledger_state: ledger.accumulator(),
    };

    let tachygram_inclusion_proof = ledger.prove_claim_inclusion(&tachygram);

    // State transition proof for sigma_alice
    let sigma_state_transition_proof =
        AccountState::genesis(&genesis, &(tachygram, tachygram_inclusion_proof), &sigma);

    (sigma, tachygram, sigma_state_transition_proof)
}

fn main() {
    let mut rng: StdRng = rand::make_rng();
    let alice_max_preconf_depth = 0;
    let bob_max_preconf_depth = 1;
    let revocation_list = Vec::new();

    // Instantiate a new ledger
    let mut ledger = Ledger::new();

    // Initialise Alice's AccountState
    let alice_seed = IDSeed::random(&mut rng);
    let (mut sigma_alice, alice_genesis_tachygram, sigma_alice_state_transition_proof) =
        initialise_account(&mut rng, alice_seed, &mut ledger);
    // Instantiate Alice's hardware
    let mut alice_hardware = Hardware::new(
        alice_genesis_tachygram.msg,
        alice_max_preconf_depth,
        revocation_list.clone(),
    );
    let alice_hardware_signature = Hardware::genesis(&alice_hardware, &(), &alice_hardware);

    // Initialise Bob's AccountState
    let bob_seed = IDSeed::random(&mut rng);
    let (mut sigma_bob, bob_genesis_tachygram, sigma_bob_state_transition_proof) =
        initialise_account(&mut rng, bob_seed, &mut ledger);
    // Instantiate bob's hardware
    let mut bob_hardware = Hardware::new(
        bob_genesis_tachygram.msg,
        bob_max_preconf_depth,
        revocation_list,
    );

    // Mint a $5 note to Alice out of thin air
    // FIXME do not allow note construction in production
    let minted_note = Note {
        owner: sigma_alice.id(),
        value: Value(5),
        serial_number: SerialNumber::random(&mut rng),
        ledger_state: Some(ledger.accumulator()),
    };

    // Uniqueness proof for `minted_note` in `sigma_alice`
    let minted_note_uniqueness_proof =
        sigma_alice.prove_claim_uniqueness(&minted_note.serial_number, &());

    // Add $5 note to Alice's balance
    let sigma_alice_state_transition_proof = sigma_alice.update(
        &minted_note,
        &note::ValidityProof::Mint(minted_note_uniqueness_proof),
        &sigma_alice_state_transition_proof,
    );

    // Alice creates $1 Note addressed to Bob
    let a2b_note = Note {
        owner: sigma_bob.id(),
        value: Value(1),
        serial_number: SerialNumber::random(&mut rng),
        ledger_state: None,
    };

    // Alice updates her balance to decrease $1
    let sigma_alice_state_transition_proof = sigma_alice.update(
        &a2b_note,
        &note::ValidityProof::Spend,
        &sigma_alice_state_transition_proof,
    );

    // Alice creates a new ephemeral private key
    let alice_privkey = sigma_alice.privkey;
    let mut sigma_alice = {
        let new_privkey = PrivateKey::random(&mut rng);
        sigma_alice.new_privkey(new_privkey)
    };

    // Generate alice_tachygram
    let (alice_tachygram, alice_tachygram_sig) = {
        let blind = rng.random();
        alice_privkey.sign_account_state(&sigma_alice.commit(blind))
    };

    // Sign alice_tachygram with alice_hardware
    // FIXME Bob should verify this
    let alice_hardware_claim_validity_proof = {
        let alice_hardware_signature = alice_hardware.sign_nonce_and_state_cm();
        alice_hardware.hardware_claim_proof(alice_hardware_signature)
    };

    alice_hardware.update(
        &alice_tachygram,
        &alice_tachygram_sig,
        &alice_hardware_signature,
    );

    // Inclusion proof of `a2b_note` in `sigma_alice`
    let a2b_note_inclusion_proof = sigma_alice.prove_claim_inclusion(&a2b_note);

    // Uniqueness proof for `a2b_note` in `sigma_bob`
    let a2b_note_uniqueness_proof = sigma_bob.prove_claim_uniqueness(&a2b_note.serial_number, &());

    // Bob receives $1 from Alice's unfinalised account state.
    // He checks the hardware proof.
    let sigma_bob_state_transition_proof = sigma_bob.update(
        &a2b_note,
        &note::ValidityProof::Receive(
            // FIXME take HardwareProof here
            sigma_alice_state_transition_proof,
            a2b_note_inclusion_proof,
            a2b_note_uniqueness_proof,
        ),
        &sigma_bob_state_transition_proof,
    );

    // Bob adds a2b_note and the corresponding (tachygram, signature) to his
    // firmware's `unfinalised_notes`
    // FIXME alice_genesis_tachygram should not have a corresponding sig
    bob_hardware.firmware.unfinalised_notes.push((
        a2b_note,
        (alice_genesis_tachygram, alice_tachygram_sig),
        (alice_tachygram, alice_tachygram_sig),
    ));

    // Bob submits Alice's tachygram to the ledger
    for (_, (old_tachygram, old_sig), (tachygram, sig)) in
        bob_hardware.firmware.unfinalised_notes.iter()
    {
        ledger.update(old_tachygram, old_sig, &ledger.signature());

        ledger.update(tachygram, sig, &ledger.signature());
    }

    // Finalise sigma_alice and ingest alice_tachygram uniqueness and inclusion
    // proofs
    // FIXME this should be done by Bob, but Alice needs to update her
    // ledger_state
    let sigma_alice_state_transition_proof = sigma_alice.finalise(
        &sigma_alice_state_transition_proof,
        &alice_genesis_tachygram,
        &alice_tachygram,
        &ledger,
    );

    // Bob updates his state using Alice's finalised state
    let _sigma_bob_state_transition_proof = sigma_bob.update(
        &a2b_note,
        &note::ValidityProof::Receive(
            sigma_alice_state_transition_proof,
            a2b_note_inclusion_proof,
            a2b_note_uniqueness_proof,
        ),
        &sigma_bob_state_transition_proof,
    );
}
