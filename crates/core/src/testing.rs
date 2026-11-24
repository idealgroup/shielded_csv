//! Shared test fixtures, for this crate's unit tests and (behind the
//! `testing` feature) downstream crates' tests.

use secp256k1::SecretKey;

use crate::account::AccountState;
use crate::claim::sigil::{AccountStateCommitment, PublisherKey, Sigil, encode_bundle};
use crate::hash::ZERO_DIGEST;
use crate::ledger::StateRoot;
use crate::ledger::batch::L2Block;
use crate::resource::id::{ID, IDSeed, PrivateKey, PublicKey};
use crate::validator::{AttestedRoot, ValidatorKey};
use crate::vrpc::{FullVrpc, VrpcConfig};

/// A deterministic signed BOLT11 invoice for withdrawal integration tests.
/// `None` leaves the amount for the payer; the payment hash is SHA256 of
/// `preimage`. Testnet3 and testnet4 share BOLT11's testnet currency prefix.
pub fn lightning_invoice(
    network: crate::claim::withdrawal::L1Network,
    preimage: crate::hash::Digest,
    timestamp: u64,
    expiry: u64,
    amount_msat: Option<u64>,
) -> String {
    use bitcoin::hashes::Hash;
    use lightning_invoice::{Currency, InvoiceBuilder, PaymentSecret};
    use std::time::Duration;
    let currency = match network {
        bitcoin::Network::Bitcoin => Currency::Bitcoin,
        bitcoin::Network::Testnet | bitcoin::Network::Testnet4 => Currency::BitcoinTestnet,
        bitcoin::Network::Signet => Currency::Signet,
        bitcoin::Network::Regtest => Currency::Regtest,
    };
    let mut builder = InvoiceBuilder::new(currency)
        .description("Glass Coins withdrawal fixture".to_owned())
        .payment_hash(bitcoin::hashes::sha256::Hash::hash(&preimage))
        .payment_secret(PaymentSecret([8u8; 32]))
        .duration_since_epoch(Duration::from_secs(timestamp))
        .expiry_time(Duration::from_secs(expiry))
        .min_final_cltv_expiry_delta(18);
    if let Some(amount) = amount_msat {
        builder = builder.amount_milli_satoshis(amount);
    }
    builder
        .build_signed(|message| {
            secp256k1::SECP256K1
                .sign_ecdsa_recoverable(message, &SecretKey::from_slice(&[9u8; 32]).unwrap())
        })
        .unwrap()
        .to_string()
}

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
    let state = AccountState::genesis(id.identity(), pubkey, nullifier, ledger_state);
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
    let account = crate::relations::state_transition::genesis::genesis(
        seed.salt(),
        state,
        0,
        crate::parameters::UNIQUENESS_WINDOW,
    )
    .expect("fixture satisfies Genesis");
    (id, account)
}

/// Refresh the statement of a stub proof after a test sets up a synthetic
/// state directly. Use checked transitions when the fixture is testing the
/// account chain itself.
pub fn refresh_account_stub(account: &mut crate::relations::state_transition::Account) {
    account.proof.commitment = account.state.commit(account.blind);
    account.proof.ledger_state = account.state.ledger_state;
    account.proof.anchor = account.state.anchor;
    account.proof.sent_root = account.state.sent_root();
    account.proof.finalised_index = account.state.finalised_index;
}

/// The state [`crate::relations::state_transition::ratchet::ratchet`] should
/// accept as the claimed successor of `finalised`, once the finalising sigil
/// actually landed under `publication_root` and `new_nullifier` was freshly
/// drawn for the next slot — the witness a real prover would present to it.
///
/// Both ledger fields end at `publication_root`, the publication proof's own
/// ledger state — the spec's
/// `σ.anchor = σ.ledgerState = Π_publish.ledgerState` — and every sent coin
/// is finalised.
pub fn advanced_account_state(
    finalised: &AccountState,
    new_nullifier: PublicKey,
    publication_root: StateRoot,
) -> AccountState {
    let mut state = finalised.clone();
    state.pubkey = state.nullifier_pubkey;
    state.nullifier_pubkey = new_nullifier;
    state.anchor = publication_root;
    state.ledger_state = publication_root;
    state.finalised_index = state.sent_count();
    state
}

/// A validly-signed [`Sigil`] by `key` committing to `commitment`, anchored
/// at the genesis root — a second transition under a key a wallet already
/// used, for tests of what a publication has to match.
pub fn sigil_committing_to_key(key: &PrivateKey, commitment: AccountStateCommitment) -> Sigil {
    key.sign_account_state(&commitment, StateRoot::genesis().digest())
}

/// `sigil` with its signature's response scalar changed: the same public
/// nonce and published fields, a signature that no longer verifies.
pub fn with_bad_response(mut sigil: Sigil) -> Sigil {
    let mut bytes = sigil.sig.0.serialize();
    bytes[63] ^= 1;
    sigil.sig = crate::claim::sigil::Signature(
        secp256k1::schnorr::Signature::from_slice(&bytes).expect("64 bytes"),
    );
    sigil
}

/// A deterministic [`ValidatorKey`] from a single seed byte.
pub fn validator_key(byte: u8) -> ValidatorKey {
    ValidatorKey::new(SecretKey::from_slice(&[byte; 32]).unwrap())
}

/// `root` as attested by `key` on the unbound test network and checked
/// against it — what a client holds after asking the validator it pins.
pub fn attested(key: &ValidatorKey, root: StateRoot) -> AttestedRoot {
    let network = crate::parameters::NetworkId::unbound();
    key.sign(&network, root)
        .attested(&key.public(), &network)
        .expect("the key's own signature")
}

/// A fresh, in-memory [`FullVrpc`] over an empty ledger — for tests that
/// need a real [`crate::vrpc::NonInclusionResponse`] / [`crate::vrpc::InclusionResponse`]
/// rather than a mock. Its root is [`StateRoot::empty`] until a test ingests
/// blocks into it; archival, so it can serve inclusion (publication) proofs
/// too, not just the window queries a pruned `Vrpc` would.
pub fn test_vrpc() -> FullVrpc {
    FullVrpc::new_for_testing(VrpcConfig {
        uniqueness_window: 8,
        max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
        retention: 16,
    })
}

/// As [`test_vrpc`], but configured with the protocol's real consensus window
/// [`crate::parameters::UNIQUENESS_WINDOW`] rather than a small test-speed window — needed
/// wherever [`crate::vrpc::RangeNonInclusionResponse::verify`]'s window-match
/// check is exercised, since it rejects a response whose `uniqueness_window`
/// disagrees with the caller's trusted `B` (see
/// [`crate::relations::exclusion::check_exclusion`]).
pub fn range_vrpc() -> FullVrpc {
    FullVrpc::new(VrpcConfig {
        uniqueness_window: crate::parameters::UNIQUENESS_WINDOW,
        max_anchor_age: crate::parameters::MAX_ANCHOR_AGE,
        retention: crate::parameters::UNIQUENESS_WINDOW,
    })
}

/// The default test validator: what the test nodes sign roots, receipts
/// and validator-sequenced blocks with.
pub fn test_validator() -> ValidatorKey {
    validator_key(5)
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

/// `block` with its sigils replaced by `sigils`, signed again by
/// [`test_validator`]: a different body at the same ordinal under the same
/// root, as a validator signing a second block at an ordinal would make.
/// Its signature verifies; its body does not produce its root.
pub fn rebodied(block: &L2Block, sigils: Vec<Sigil>) -> L2Block {
    let mut sigils = sigils;
    sigils.sort_by_key(crate::claim::sigil::publication_order);
    let published: Vec<_> = sigils.iter().map(Sigil::published).collect();
    let signature = test_validator().sign_block(
        &crate::parameters::NetworkId::unbound(),
        block.ordinal,
        &published,
        &block.root,
    );
    L2Block {
        sigils,
        signature,
        ..block.clone()
    }
}

/// A DA payload: `sigils` bundled and signed by [`test_publisher`]. The common
/// fixture wherever a test feeds a block to a ledger.
pub fn bundle(sigils: &[Sigil]) -> Vec<u8> {
    encode_bundle(&test_publisher().sign(sigils.to_vec()))
}
