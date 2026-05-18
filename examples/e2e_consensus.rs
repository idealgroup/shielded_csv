use rand::{RngExt, rngs::StdRng};
use shielded_csv::{
    claim::{
        note::{self, Note, SerialNumber},
        tachygram::{Tachygram, WellFormationProof},
    },
    resource::{
        id::{ID, IDSeed, PrivateKey},
        value::Value,
    },
    state::{
        State,
        account::{AccountState, GenesisAccount, StateTransitionProof},
        ledger::Ledger,
    },
};

fn initialise_account(
    rng: &mut StdRng,
    seed: IDSeed,
    ledger: &mut Ledger,
) -> (
    AccountState,
    Tachygram,
    WellFormationProof,
    StateTransitionProof,
) {
    let privkey = seed.derive_privkey();

    // Alice's genesis account
    let genesis = GenesisAccount::from_seed(seed, rng);

    // Alice's genesis tachygram
    let blind = rng.random();
    let genesis_commitment = genesis.commit(blind);
    // Sign genesis account with privkey
    let (tachygram, well_formation_proof, sig) =
        privkey.sign_account_state(seed, &genesis_commitment);

    // Submit tachygram to ledger
    ledger.update(
        &tachygram,
        &(sig, well_formation_proof),
        &ledger.signature(),
    );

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
    let sigma_state_transition_proof = AccountState::genesis(
        &genesis,
        &(tachygram, tachygram_inclusion_proof, blind),
        &sigma,
    );

    (
        sigma,
        tachygram,
        well_formation_proof,
        sigma_state_transition_proof,
    )
}

fn main() {
    let mut rng: StdRng = rand::make_rng();

    // Instantiate a new ledger
    let mut ledger = Ledger::new();

    // Initialise Alice's AccountState
    let alice_seed = IDSeed::random(&mut rng);
    let (
        mut sigma_alice,
        alice_genesis_tachygram,
        _alice_genesis_well_formation_proof,
        sigma_alice_state_transition_proof,
    ) = initialise_account(&mut rng, alice_seed, &mut ledger);

    // Initialise Bob's AccountState
    let bob_seed = IDSeed::random(&mut rng);
    let (
        mut sigma_bob,
        _bob_genesis_tachygram,
        _bob_genesis_well_formation_proof,
        sigma_bob_state_transition_proof,
    ) = initialise_account(&mut rng, bob_seed, &mut ledger);

    // Mint a $5 note to Alice out of thin air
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
    let mut a2b_note = Note {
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
    let (alice_tachygram, alice_well_formation_proof, alice_tachygram_sig) = {
        let blind = rng.random();
        alice_privkey.sign_account_state(sigma_alice.id().randomness, &sigma_alice.commit(blind))
    };

    // Submit alice_tachygram to ledger
    ledger.update(
        &alice_tachygram,
        &(alice_tachygram_sig, alice_well_formation_proof),
        &ledger.signature(),
    );

    // Finalise sigma_alice and ingest alice_tachygram uniqueness and inclusion
    // proofs
    let (sigma_alice_state_transition_proof, accumulator) = sigma_alice_state_transition_proof
        .finalise(&alice_genesis_tachygram, &alice_tachygram, &ledger);

    let sigma_alice_state_transition_proof =
        sigma_alice.update_ledger_state(sigma_alice_state_transition_proof, accumulator);

    // Update a2b_note ledger_state
    a2b_note.ledger_state = Some(sigma_alice.ledger_state);

    // Inclusion proof of `a2b_note` in `sigma_alice`
    let a2b_note_inclusion_proof = sigma_alice.prove_claim_inclusion(&a2b_note);

    // Uniqueness proof for `a2b_note` in `sigma_bob`
    let a2b_note_uniqueness_proof = sigma_bob.prove_claim_uniqueness(&a2b_note.serial_number, &());

    // Bob receives $1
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
