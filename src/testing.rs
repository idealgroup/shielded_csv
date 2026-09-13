//! Shared `#[cfg(test)]` fixtures, so the crate's unit tests don't each
//! re-declare the same helpers.

use secp256k1::SecretKey;

use crate::account::AccountState;
use crate::claim::sigil::{AccountStateCommitment, Sigil, encode_bundle};
use crate::hash::ZERO_DIGEST;
use crate::ledger::{StateRoot, ValidatorKey};
use crate::publisher::PublisherKey;
use crate::resource::id::{ID, IDSeed, PrivateKey, PublicKey};
use crate::vrpc::{FullVrpc, VrpcConfig};

/// A distinct, validly-signed [`Sigil`] for `i`: a deterministic genesis key
/// derived from `i` against the zero ledger accumulator, signing a dummy
/// account-state commitment, anchored at the genesis root. The common
/// fixture across the crate's unit tests.
pub fn sigil(i: u128) -> Sigil {
    sigil_anchored(i, StateRoot::genesis())
}

/// [`sigil`] anchored at `anchor`, for histories longer than `A` blocks,
/// where the genesis root goes stale.
pub fn sigil_anchored(i: u128, anchor: StateRoot) -> Sigil {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(&i.to_le_bytes());
    IDSeed(bytes)
        .genesis_privkey(&ZERO_DIGEST)
        .sign_account_state(&AccountStateCommitment::dummy(i), anchor.digest())
}

/// A well-formed genesis `(ID, AccountState)` pair for `seed` at
/// `ledger_state`, built via the wallet's own (canonical, un-inlined)
/// derivations — the witness a real prover would present to
/// [`crate::relations::state_transition::genesis::genesis`].
pub fn genesis_account_state_at(seed: IDSeed, ledger_state: StateRoot) -> (ID, AccountState) {
    let id = ID {
        randomness: seed,
        ledger_accumulator: ledger_state.digest(),
    };
    let pubkey = id.genesis_privkey().derive_pubkey();
    let nullifier = id.ephemeral_privkey(1).derive_pubkey();
    let state = AccountState::genesis(
        crate::state::account::schnorr_sig::random_nonce(&mut rand::make_rng()),
        id.identity(),
        pubkey,
        nullifier,
        ledger_state,
    );
    (id, state)
}

/// A deterministic genesis [`AccountState`] at the genesis root, for tests
/// that only need *some* well-formed account state to operate on.
pub fn genesis_account_state() -> AccountState {
    genesis_account_state_at(IDSeed([6u8; 32]), StateRoot::genesis()).1
}

/// [`genesis_account_state_at`], wrapped as an
/// [`Account`](crate::relations::state_transition::Account) already carrying
/// its `Genesis` [`AccountValidityProof`](crate::relations::state_transition::AccountValidityProof)
/// — the fixture other relations' tests chain from, without each separately
/// re-deriving the wrapping.
pub fn genesis_account_at(
    seed: IDSeed,
    ledger_state: StateRoot,
) -> (ID, crate::relations::state_transition::Account) {
    let (id, state) = genesis_account_state_at(seed, ledger_state);
    let proof = crate::relations::state_transition::AccountValidityProof {
        relation: crate::relations::state_transition::RelationProof::Genesis(
            crate::relations::state_transition::genesis::GenesisProof,
        ),
        anchor: state.anchor,
        finalised_root: state.finalised_root(),
    };
    let account = crate::relations::state_transition::Account { state, proof };
    (id, account)
}

/// [`genesis_account_at`] relabelled as an account that has already
/// initialised — the prior
/// [`ratchet`](crate::relations::state_transition::ratchet::ratchet) requires,
/// since a genesis account's first spend has to go through
/// [`initialise`](crate::relations::state_transition::initialise::initialise).
/// The state is identical; only the proof it carries differs.
pub fn initialised_account_at(
    seed: IDSeed,
    ledger_state: StateRoot,
) -> (ID, crate::relations::state_transition::Account) {
    let (id, mut account) = genesis_account_at(seed, ledger_state);
    account.state.initialised = true;
    account.proof = account.proof.advanced_by(
        crate::relations::state_transition::RelationProof::Initialise(
            crate::relations::state_transition::initialise::InitialiseProof,
        ),
    );
    (id, account)
}

/// The state [`crate::relations::state_transition::initialise::initialise`]
/// / [`crate::relations::state_transition::ratchet::ratchet`] should accept
/// as the claimed successor of `finalised`, once the finalising sigil actually
/// landed under `publication_root` and `new_nullifier` was freshly drawn for
/// the next slot — the witness a real prover would present to either relation.
///
/// Both ledger fields end at `publication_root`, the publication proof's own
/// ledger state — the spec's
/// `σ.anchor = σ.ledgerState = Π_publish.ledgerState` — and `finalising`'s
/// coins move out of `sentCoins` with their times set to that same root.
pub fn advanced_account_state(
    finalised: &AccountState,
    new_nullifier: PublicKey,
    publication_root: StateRoot,
    finalising: &[crate::claim::coin::Coin],
) -> AccountState {
    let mut state = finalised.clone();
    state.initialised = true;
    state.pubkey = state.nullifier_pubkey;
    state.nullifier_pubkey = new_nullifier;
    state.nullifier_nonce = None;
    state.anchor = publication_root;
    state.ledger_state = publication_root;
    state.sent_coins.clear();
    state.finalised_sent_coins.extend(
        finalising
            .iter()
            .map(|coin| coin.anchored(publication_root)),
    );
    state
}

/// A validly-signed [`Sigil`] by `key` committing to `commitment`, anchored
/// at the genesis root — a second transition under a key a wallet already
/// used, for tests of what a publication has to match.
pub fn sigil_committing_to_key(key: &PrivateKey, commitment: AccountStateCommitment) -> Sigil {
    key.sign_account_state(&commitment, StateRoot::genesis().digest())
}

/// A deterministic [`ValidatorKey`] from a single seed byte.
pub fn validator_key(byte: u8) -> ValidatorKey {
    ValidatorKey::new(SecretKey::from_slice(&[byte; 32]).unwrap())
}

/// A fresh, in-memory [`FullVrpc`] over an empty ledger, signed by a
/// deterministic validator key — for tests that need a real, self-verifying
/// [`crate::vrpc::NonInclusionResponse`] / [`crate::vrpc::InclusionResponse`]
/// rather than a mock. Its root is [`StateRoot::empty`] until a test ingests
/// blocks into it; archival, so it can serve inclusion (publication) proofs
/// too, not just the window queries a pruned `Vrpc` would.
pub fn test_vrpc() -> FullVrpc {
    FullVrpc::new(
        VrpcConfig {
            window_blocks: 8,
            retention_blocks: 16,
        },
        validator_key(0xaa),
    )
}

/// As [`test_vrpc`], but configured with the protocol's real consensus window
/// [`crate::parameters::B`] rather than a small test-speed window — needed
/// wherever [`crate::vrpc::RangeNonInclusionResponse::verify`]'s window-match
/// check is exercised, since it rejects a response whose `window_blocks`
/// disagrees with the caller's trusted `B` (see
/// [`crate::relations::exclusion::check_exclusion`]).
pub fn range_vrpc() -> FullVrpc {
    FullVrpc::new(
        VrpcConfig {
            window_blocks: crate::parameters::B,
            retention_blocks: crate::parameters::B,
        },
        validator_key(0xaa),
    )
}

/// A deterministic [`PublisherKey`] from a single seed byte.
pub fn publisher_key(byte: u8) -> PublisherKey {
    PublisherKey::new(SecretKey::from_slice(&[byte; 32]).unwrap())
}

/// The default test publisher — the identity [`bundle`] signs with, and what
/// sigils ingested from it are attributed to.
pub fn test_publisher() -> PublisherKey {
    publisher_key(0xbb)
}

/// A DA payload: `sigils` bundled and signed by [`test_publisher`]. The common
/// fixture wherever a test feeds a block to a ledger.
pub fn bundle(sigils: &[Sigil]) -> Vec<u8> {
    encode_bundle(&test_publisher().sign(sigils.to_vec()))
}

/// Serve `router` on an ephemeral local port and return its base URL. Spawns a
/// background task for the lifetime of the test process.
pub async fn spawn_router(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}
