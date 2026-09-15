//! Initialise: an account's first ratchet, run once its genesis sigil is
//! published. Shaped like [`super::ratchet`], with one extra tie checked
//! first: the account's derived genesis key must be the one that actually
//! signed the published point.

use secp256k1::{Parity, SECP256K1, Scalar, SecretKey};

use crate::{
    claim::{coin::Coin, sigil::Sigil},
    hash::hash_bytes,
    relations::exclusion::ExclusionEvidence,
    resource::id::{ID, IDSeed, tag},
    vrpc::InclusionResponse,
};

/// A scalar as BIP340 effectively signs with it: negated when its own point
/// has odd Y, since the scheme carries points x-only and so commits to the
/// even-Y representative of each.
///
/// Both the nonce and the key go through this. Without it `k + e·x = s` holds
/// only when both points happen to have even Y — a coin flip either way, so
/// three quarters of genuine signatures would be rejected.
fn x_only_scalar(secret: SecretKey) -> SecretKey {
    match secret.x_only_public_key(SECP256K1).1 {
        Parity::Even => secret,
        Parity::Odd => secret.negate(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InitialiseProof;

impl InitialiseProof {
    pub fn verify(&self) -> bool {
        true
    }
}

/// Check that `initialised` is the account's correctly-initialised first live
/// state, from `genesis` (Σ) and the sigil (ξ) that published it, with `blind`
/// opening ξ's commitment to Σ's plaintext fields.
///
/// `genesis` is the account as it stands going into its *first* publication,
/// not necessarily a pristine genesis account: genesis needs no on-chain
/// publication, so an account can update its ledger state and receive and
/// send coins any number of times before it ever initialises, by which point
/// its balance and coin lists have moved on from the blank ones
/// [`super::genesis::genesis`] checks. Its validity is carried by
/// `genesis.proof` instead, covering whichever chain of relations produced it.
/// What makes this transition *the* initialising one is the key it spends —
/// constraint 1 below, which only the genesis state's own slot ever holds.
///
/// `identity` is checked here rather than at
/// [`super::genesis::genesis`]: this is the first relation holding both the
/// `ID` and a state that must agree with it, and `check_advance`
/// carries `identity` forward unchanged, so constraining it once fixes it for
/// every later state.
///
/// The two Initialise-specific constraints are checked directly as arithmetic
/// over field elements:
///
/// 1. **`x = privkey = H(id)`**: ξ's exposed public key must equal `[x]G` for
///    the account's derived genesis scalar `x`.
/// 2. **`k + e·x = s (mod r)`**, `r` the secp256k1 group order: `s` and `e`
///    come from ξ's signature (every
///    [`Signature`](crate::claim::sigil::Signature) stores its own
///    challenge), and `k` is `genesis.state.nullifier_nonce`, the nonce that
///    state committed to before `e` could be known. Neither is re-derived
///    here: consensus already verifies every sigil's signature at ledger
///    ingest, which is what makes taking `e` as a witness sound rather than a
///    circuit needing to recompute BIP340's tagged hash. `k + e·x` is two
///    secp256k1 scalar tweaks — each a mod-`r` field operation — compared
///    byte-for-byte against `s`.
///
/// `exclusion` and `publication` are the evidence about ξ, checked against
/// the consensus window `window_blocks` (`B`, a public input). They, and
/// every remaining constraint on `initialised`, are `check_advance`,
/// shared with [`super::ratchet::ratchet`].
#[allow(clippy::too_many_arguments)]
pub fn initialise(
    id: ID,
    genesis: super::Account,
    initialised: crate::account::AccountState,
    blind: u128,
    sigil: Sigil,
    exclusion: ExclusionEvidence,
    publication: InclusionResponse,
    finalising: Vec<Coin>,
    ledger_consistency: impl Into<crate::ledger::mmr::MmrConsistencyProof>,
    window_blocks: u32,
) -> super::Account {
    assert!(
        genesis.verify(),
        "genesis account validity proof does not verify"
    );

    assert!(
        !genesis.state.initialised,
        "account has already been initialised"
    );

    // The ID's accumulator is the account's anchor, which `genesis` set and
    // no relation before this one moves; so the identity and genesis key
    // checked below derive from the very root the exclusion range starts at,
    // and one ID cannot stand up two accounts anchored at different roots.
    assert_eq!(
        genesis.state.anchor.digest(),
        id.ledger_accumulator,
        "the account's anchor is not the accumulator its ID binds"
    );

    // identity = H(0x01 ‖ seed ‖ ledger_accumulator) — the value addresses
    // commit to, and so the credential an incoming coin is opened against.
    // Checked as the literal hash step a circuit would perform, sharing only
    // the preimage layout with `resource::id`.
    assert_eq!(
        genesis.state.identity,
        hash_bytes(&IDSeed::tagged(
            tag::IDENTITY,
            &id.randomness.0,
            &id.ledger_accumulator
        )),
        "identity != H(id)"
    );

    // Constraint 1: x = H(id), tied to the point ξ published.
    let x = id.genesis_privkey();
    assert_eq!(
        sigil.pubkey,
        x.derive_pubkey(),
        "sigil's exposed pubkey is not [H(id)]G"
    );

    // Constraint 2: k + e·x = s (mod r), over the x-only forms of both
    // scalars — see `x_only_scalar`.
    let nonce = x_only_scalar(
        genesis
            .state
            .nullifier_nonce
            .expect("genesis state must commit a nonce before its first spend"),
    );
    let x = x_only_scalar(x.0);
    let s: [u8; 32] = sigil.sig.0.serialize()[32..].try_into().unwrap();
    let challenge = sigil.sig.1.to_scalar();

    let e_times_x = x
        .mul_tweak(&challenge)
        .expect("negligible: e·x tweak is zero");
    let k_plus_ex = nonce
        .add_tweak(&Scalar::from(e_times_x))
        .expect("negligible: k+e·x tweak is zero");
    assert_eq!(
        k_plus_ex.secret_bytes(),
        s,
        "k + e·x != s under the account's genesis key"
    );

    let proof = super::check_advance(
        &genesis.state,
        &initialised,
        &sigil,
        &exclusion,
        &publication,
        &finalising,
        blind,
        &ledger_consistency.into(),
        window_blocks,
        super::RelationProof::Initialise(InitialiseProof),
    );
    super::Account {
        state: initialised,
        proof,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{account::AccountState, ledger::StateRoot, relations::state_transition::Account};
    use secp256k1::SecretKey;

    fn genesis_fixture() -> (ID, Account, StateRoot) {
        let seed = crate::resource::id::IDSeed([4u8; 32]);
        let root = StateRoot::genesis();
        let (id, account) = crate::testing::genesis_account_at(seed, root);
        (id, account, root)
    }

    /// The exclusion witness for an account's first publication: its genesis
    /// key unpublished from the genesis leaf — the account's anchor from
    /// birth — chained to the root the claim anchors at.
    fn evidence_from_birth(
        vrpc: &crate::vrpc::FullVrpc,
        genesis_key: crate::resource::id::PublicKey,
        claimed_anchor: &StateRoot,
    ) -> ExclusionEvidence {
        let range = vrpc
            .range_non_inclusion_as_of(
                crate::claim::sigil::Nullifier::from(genesis_key),
                &StateRoot::genesis(),
                &StateRoot::genesis(),
            )
            .expect("the genesis leaf is always retained");
        let chain = vrpc
            .root_consistency_between(&StateRoot::genesis(), claimed_anchor)
            .expect("the claim anchors after genesis")
            .proof;
        ExclusionEvidence { range, chain }
    }

    #[test]
    fn ties_the_genesis_key_to_the_signature_it_published() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        // The genesis state's spend has picked its nonce before it commits.
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state_with_nonce(&commitment, anchor, &nonce);
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        let account = initialise(
            id,
            genesis.clone(),
            initialised.clone(),
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );

        assert!(account.proof.verify());
        assert_eq!(account.state, initialised);
        assert_eq!(account.proof.anchor, publication_root);
        assert_eq!(initialised.pubkey, genesis.state.nullifier_pubkey);
        assert_eq!(initialised.nullifier_pubkey, new_nullifier);
        assert_eq!(initialised.anchor, publication_root);
        assert_eq!(initialised.ledger_state, publication_root);
    }

    /// Initialising twice would re-run the genesis-key checks against a
    /// state that has already moved past that key. The mirror of `ratchet`'s
    /// own guard, and the reason the two cannot both apply to one state.
    #[test]
    #[should_panic(expected = "already been initialised")]
    fn rejects_an_account_that_has_already_initialised() {
        let (id, mut genesis, root) = genesis_fixture();
        genesis.state.nullifier_nonce = Some(SecretKey::from_slice(&[9u8; 32]).unwrap());
        genesis.state.initialised = true;

        let mut vrpc = crate::testing::test_vrpc();
        let sigil = id
            .genesis_privkey()
            .sign_account_state(&genesis.state.commit(0), root.digest());
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            id.ephemeral_privkey(2).derive_pubkey(),
            publication.signed_root.root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            0,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    /// `identity` is what addresses commit to, so it is the credential an
    /// incoming coin is opened against. Nothing before this relation
    /// constrains it.
    /// An ID bound to one root cannot initialise an account anchored at
    /// another, however consistently the state's identity and key derive
    /// from that ID: the range the account proves exclusion over starts at
    /// its anchor, so the two have to be the same root.
    #[test]
    #[should_panic(expected = "not the accumulator its ID binds")]
    fn rejects_an_id_bound_to_a_root_other_than_the_anchor() {
        let (_, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        vrpc.ingest_block(1, [crate::testing::bundle(&[crate::testing::sigil(1)])]);
        let later_root = vrpc
            .non_inclusion(crate::claim::sigil::Nullifier::RESERVED)
            .signed_root
            .root;
        // The same seed bound to a later root: a different identity and
        // genesis key, which the state is rewritten to carry while its
        // anchor stays at the root `genesis` bound.
        let id = ID {
            randomness: crate::resource::id::IDSeed([4u8; 32]),
            ledger_accumulator: later_root.digest(),
        };
        genesis.state.identity = id.identity();
        genesis.state.pubkey = id.genesis_privkey().derive_pubkey();
        assert_eq!(genesis.state.anchor, root);

        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let sigil = id.genesis_privkey().sign_account_state_with_nonce(
            &commitment,
            later_root.digest(),
            &nonce,
        );
        vrpc.ingest_block(2, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );
        let exclusion = evidence_from_birth(&vrpc, genesis.state.pubkey, &publication_root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication_root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "identity != H(id)")]
    fn rejects_an_identity_not_derived_from_the_id() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);
        genesis.state.identity = [9u8; 32];

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state_with_nonce(&commitment, anchor, &nonce);
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "k + e")]
    fn rejects_a_sigil_not_signed_with_the_committed_nonce() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        let wrong_nonce = SecretKey::from_slice(&[1u8; 32]).unwrap();
        // The state commits to `nonce`...
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        // ...but the sigil was actually signed with a different one.
        let sigil =
            id.genesis_privkey()
                .sign_account_state_with_nonce(&commitment, anchor, &wrong_nonce);
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "[H(id)]G")]
    fn rejects_a_sigil_exposing_a_different_key() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        // Signed by an unrelated key, not the account's genesis key.
        let other_key = SecretKey::from_slice(&[2u8; 32]).unwrap();
        let sigil = crate::resource::id::PrivateKey(other_key).sign_account_state_with_nonce(
            &commitment,
            anchor,
            &nonce,
        );
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    /// The initialised anchor is the root the publication proof is verified
    /// under, so a wrong one fails there — before the state comparison.
    #[test]
    #[should_panic(expected = "does not chain to the claimed anchor")]
    fn rejects_a_initialised_state_with_the_wrong_anchor() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state_with_nonce(&commitment, anchor, &nonce);
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let mut initialised: AccountState = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );
        initialised.anchor = StateRoot([1u8; 32]);

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "does not open to the finalised state")]
    fn rejects_a_sigil_whose_commitment_does_not_match_the_genesis_state() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let anchor = root.digest();
        // Signed over a commitment to a *different* blind than the relation
        // is told to check against (0, below).
        let sigil = id.genesis_privkey().sign_account_state_with_nonce(
            &genesis.state.commit(1),
            anchor,
            &nonce,
        );
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            0,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    #[test]
    #[should_panic(expected = "publication proof")]
    fn rejects_a_publication_proof_for_a_different_transition() {
        let (id, mut genesis, root) = genesis_fixture();
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state_with_nonce(&commitment, anchor, &nonce);
        // A different, unrelated sigil is what actually landed.
        let other = crate::testing::sigil(42);
        vrpc.ingest_block(1, [crate::testing::bundle(&[other])]);
        let publication = vrpc
            .inclusion(other.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        initialise(
            id,
            genesis,
            initialised,
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );
    }

    /// Genesis needs no on-chain publication, so an account can receive coins
    /// (and update its ledger state) before it ever initialises: a balance on
    /// the state this relation takes is no reason to reject.
    #[test]
    fn accepts_an_account_that_received_coins_before_initialising() {
        let (id, mut genesis, root) = genesis_fixture();
        genesis.state.balance = crate::resource::value::Value(1_000_000);
        let received = Coin {
            identifier: [7u8; 32],
            recipient: crate::resource::id::Address(crate::hash::ZERO_DIGEST),
            amount: crate::resource::value::Value(1_000_000),
            anchor: root,
        };
        genesis.state.received_coins.push(received);
        let nonce = SecretKey::from_slice(&[9u8; 32]).unwrap();
        genesis.state.nullifier_nonce = Some(nonce);

        let mut vrpc = crate::testing::test_vrpc();
        let blind = 0u128;
        let commitment = genesis.state.commit(blind);
        let anchor = root.digest();
        let sigil = id
            .genesis_privkey()
            .sign_account_state_with_nonce(&commitment, anchor, &nonce);
        vrpc.ingest_block(1, [crate::testing::bundle(&[sigil])]);
        let publication = vrpc
            .inclusion(sigil.nullifier())
            .expect("sigil was ingested");
        let publication_root = publication.signed_root.root;

        let new_nullifier = id.ephemeral_privkey(2).derive_pubkey();
        let initialised = crate::testing::advanced_account_state(
            &genesis.state,
            new_nullifier,
            publication_root,
            &[],
        );

        let exclusion =
            evidence_from_birth(&vrpc, genesis.state.pubkey, &publication.signed_root.root);
        let ledger_consistency = vrpc
            .root_consistency_between(&StateRoot::genesis(), &publication.signed_root.root)
            .expect("a proof from the genesis root");
        let account = initialise(
            id,
            genesis,
            initialised.clone(),
            blind,
            sigil,
            exclusion,
            publication,
            vec![],
            ledger_consistency,
            crate::parameters::B,
        );

        assert!(account.proof.verify());
        assert_eq!(
            account.state.balance,
            crate::resource::value::Value(1_000_000)
        );
        assert_eq!(account.state.received_coins, vec![received]);
        assert_eq!(account.state, initialised);
    }

    // `check_publication`'s "publication is not later than the exclusion
    // proof's range" check has no trigger through a single, honest ledger:
    // pairing a real exclusion range with a real publication that landed at
    // or before it needs either the same ledger (where the ordinals never
    // disagree) or a foreign one (whose root the sigil's anchor-freshness
    // check at ingest rejects). It stays load-bearing as defence in depth,
    // exercised ledger-free by
    // `publication::tests::rejects_a_publication_block_no_later_than_the_exclusion_tip`.
}
