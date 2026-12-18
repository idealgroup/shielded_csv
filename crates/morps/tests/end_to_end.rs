//! The wallet histories of `tests/history` proved and decided by the
//! network's MORPS prover over a key generated here, held to its family
//! key: the slow tier (a keygen of the family and some sixty proofs), run
//! by name.

mod history;

use shielded_csv_core::parameters::{Consensus, MAX_ANCHOR_AGE, ProofSystem, UNIQUENESS_WINDOW};
use shielded_csv_morps::network::NetworkProver;

#[test]
fn the_wallet_histories_are_proved_and_decided() {
    let (bytes, key) = shielded_csv_morps::keygen().unwrap();
    assert_eq!(shielded_csv_morps::family_key(&bytes).unwrap(), key);
    // The relations pin the same key (`morps_scsv`'s `the_key_is_pinned`).
    assert_eq!(
        key.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "fec149a0b3ef79b6084db6a9d067fda1c8502d22c4373ef98de7c38883711d57"
    );

    // A network's prover takes its key directory only under its family key,
    // and is set up once: the histories run on it.
    let consensus = |key| {
        Consensus::new(MAX_ANCHOR_AGE, UNIQUENESS_WINDOW).with_proof_system(ProofSystem::Morps(key))
    };
    let mut other = key;
    other[0] ^= 1;
    assert!(NetworkProver::new(&consensus(other), Some(&bytes)).is_err());
    assert!(NetworkProver::new(&consensus(key), None).is_err());
    let prover = NetworkProver::new(&consensus(key), Some(&bytes)).unwrap();
    assert!(matches!(prover, NetworkProver::Morps(_)));

    // (a) Each payee's Receive consumes the proof bytes the sender made:
    // Bob's of her sigil, and Carol's of the finalisation she re-delivers
    // the coin under after her Ratchet.
    let uncontested = history::uncontested(&prover, UNIQUENESS_WINDOW);
    let ([sigil, finalised], [to_bob, to_carol]) = (
        uncontested.prepared.as_slice(),
        uncontested.received.as_slice(),
    ) else {
        panic!("two prepare proofs and two coins")
    };
    assert_eq!(to_bob.prepared.proof, sigil.proof);
    assert_eq!(to_carol.prepared.proof, finalised.proof);
    // (b) and (c): the same sigil prepared again after Disprove.
    history::spam_before(&prover, UNIQUENESS_WINDOW);
    history::spam_within(&prover, UNIQUENESS_WINDOW);
}
