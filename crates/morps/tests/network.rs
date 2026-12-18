//! Selecting a network's prover through its public API.

use glass_core::parameters::{Consensus, ProofSystem};
use glass_morps::network::NetworkProver;

#[test]
fn the_mock_consensus_tag_requires_the_testing_feature() {
    let consensus = Consensus::DEFAULT.with_proof_system(ProofSystem::Mock);
    for keys in [None, Some(&[][..])] {
        assert_eq!(
            NetworkProver::new(&consensus, keys).is_ok(),
            cfg!(feature = "testing")
        );
    }
}
