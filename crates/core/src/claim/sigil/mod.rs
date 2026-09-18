use bitcoin::hashes::{Hash as _, sha256};
use secp256k1::{Keypair, Message, SECP256K1, Scalar, SecretKey, XOnlyPublicKey, schnorr};
use serde::{Deserialize, Serialize};

use crate::{
    claim::Claim,
    hash::{Digest, hash_bytes, hash_pair},
    ledger::{BlockCommitment, HistoricalNonInclusion, StateRoot, block_tree},
    resource::id::{ID, PrivateKey, PublicKey},
    state::account::schnorr_sig::sign_with_custom_nonce,
    state::ledger::Validator,
};

/// A commitment to an account state (see
/// [`AccountState::commit`](crate::account::AccountState::commit)):
/// binds the identity, the keys, the balance, the roots of the three coin
/// accumulators, and the ledger roots, hidden by the account's blinding
/// factor.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct AccountStateCommitment(pub Digest);

impl AccountStateCommitment {
    /// A distinct throwaway commitment per `i` — a test fixture, not a real
    /// account-state binding.
    #[cfg(any(test, feature = "testing"))]
    pub fn dummy(i: u128) -> Self {
        Self(crate::hash::hash_bytes(&i.to_le_bytes()))
    }
}

/// A BIP340 Schnorr signature over the account-state commitment, made with
/// the nullified state's ephemeral key, paired with its Fiat–Shamir
/// challenge `e = h(P, R, msg)` (protocol format: every signature carries
/// its `e`, not only the genesis one).
///
/// Consensus independently re-derives `e` when it verifies the underlying
/// `(R, s)` signature ([`Sigil::verify`]), so this stored copy is carried but
/// not (yet) cross-checked against that derivation — mirroring
/// [`Sigil::anchor`]'s "signed but unchecked" status. What it is for: the
/// Initialise relation's `k + e·x = s` check
/// (`relations::state_transition::initialise`) takes `e` as a witness
/// instead of recomputing the tagged hash in-circuit, since consensus's own
/// verification already covers it.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct Signature(pub schnorr::Signature, pub SchnorrChallenge);

/// A BIP340 challenge `e = H(R ‖ P ‖ m)`, big-endian, as it rides alongside
/// the signature it was computed for.
///
/// Big-endian because that is how BIP340 serialises it and how
/// [`Scalar::from_be_bytes`] reads it back; [`Self::to_scalar`] is the one
/// place that conversion happens.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize, Deserialize)]
pub struct SchnorrChallenge(pub [u8; 32]);

impl SchnorrChallenge {
    /// The challenge as a secp256k1 scalar, for the arithmetic an Initialise
    /// proof does with it.
    pub fn to_scalar(self) -> Scalar {
        Scalar::from_be_bytes(self.0).expect("negligible: stored challenge >= curve order")
    }

    pub fn to_bytes(self) -> [u8; 32] {
        self.0
    }
}

/// The BIP340 message signed by / verified against a sigil: a 32-byte
/// digest binding the account-state commitment to the anchor (hashed rather
/// than signed raw, to domain-separate sigil signatures from any other
/// signature over a digest).
fn signing_message(commitment: &AccountStateCommitment, anchor: Digest) -> Message {
    Message::from_digest(hash_pair(&commitment.0, &anchor))
}

/// BIP340's tagged hash: `SHA256(SHA256(tag) ‖ SHA256(tag) ‖ data)`.
fn tagged_hash(tag: &[u8], data: &[u8]) -> [u8; 32] {
    let tag_hash = sha256::Hash::hash(tag).to_byte_array();
    let mut preimage = Vec::with_capacity(64 + data.len());
    preimage.extend_from_slice(&tag_hash);
    preimage.extend_from_slice(&tag_hash);
    preimage.extend_from_slice(data);
    sha256::Hash::hash(&preimage).to_byte_array()
}

/// BIP340's challenge scalar for a signature `(R, s)` by public key `P` over
/// message `m`: `e = int(taggedHash("BIP0340/challenge", R ‖ P ‖ m)) mod n`,
/// `n` the secp256k1 group order.
fn bip340_challenge(r: &[u8; 32], p: &[u8; 32], m: &[u8; 32]) -> Scalar {
    let mut preimage = [0u8; 96];
    preimage[..32].copy_from_slice(r);
    preimage[32..64].copy_from_slice(p);
    preimage[64..].copy_from_slice(m);
    let e = tagged_hash(b"BIP0340/challenge", &preimage);
    // `e` is a uniform 256-bit string, so it lands outside `[0, n)` with
    // probability ~2^-128 — the same negligible case
    // `IDSeed::genesis_privkey` retries around for a private key; a public
    // challenge scalar has no secrecy to lose by not retrying here.
    Scalar::from_be_bytes(e).expect("negligible: BIP340 challenge scalar >= curve order")
}

/// Pair a raw BIP340 `sig` (produced by `keypair` over `message`) with its
/// challenge `e`, into a [`Signature`].
fn signature_with_challenge(
    sig: schnorr::Signature,
    keypair: &Keypair,
    message: &Message,
) -> Signature {
    let (pubkey, _) = keypair.x_only_public_key();
    let r: [u8; 32] = sig.serialize()[..32].try_into().expect("32 bytes");
    let m: [u8; 32] = *message.as_ref();
    let e = bip340_challenge(&r, &pubkey.serialize(), &m);
    Signature(sig, SchnorrChallenge(e.to_be_bytes()))
}

/// A nullifier: the x-only bytes of the ephemeral key a sigil exposes, which
/// consensus tracks for uniqueness. Every nullifier a sigil carries is a
/// [`PublicKey`]; the one value that is not is [`Nullifier::RESERVED`], all
/// zero bytes — not a point on the curve, so no sigil can name it — which
/// consensus refuses at ingest and clients use to query a node's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Nullifier(pub Digest);

impl Nullifier {
    /// The reserved all-zero nullifier: never a key, never accepted, and so
    /// safe to ask a node about when only its signed root is wanted.
    pub const RESERVED: Self = Self([0u8; 32]);

    pub fn to_bytes(self) -> Digest {
        self.0
    }
}

impl From<PublicKey> for Nullifier {
    fn from(key: PublicKey) -> Self {
        Self(key.to_bytes())
    }
}

impl std::fmt::Display for Nullifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

/// An object that atomically:
/// - nullifies an old account state, and
/// - commits to a new account state.
#[derive(Debug, Clone, PartialEq, Eq, Copy, Serialize, Deserialize)]
pub struct Sigil {
    /// Ephemeral public key from nullified account state
    pub pubkey: PublicKey,
    /// Commitment to new account state
    pub msg: AccountStateCommitment,
    /// The most recent ledger [`StateRoot`] before this sigil's publication
    /// ([`StateRoot::digest`]), signed alongside `msg`. Lets a (future) fork
    /// check reject a sigil anchored to a block not on the canonical chain,
    /// so it can't be replayed onto a different fork.
    ///
    /// TODO: not yet enforced anywhere — no fork handling exists yet, so this
    /// is carried but unchecked. Wire in once fork detection lands.
    pub anchor: Digest,
    /// Signature
    pub sig: Signature,
}

impl Sigil {
    /// Whether `signature` is a valid Schnorr signature by this sigil's public
    /// key over its account-state commitment and anchor, carrying the
    /// challenge BIP340 derives for it.
    ///
    /// The carried challenge is checked, not just the `(R, s)` pair: the
    /// inclusion leaf commits it, and the Initialise relation takes it as
    /// the `e` in `k + e·x = s` rather than recomputing the tagged hash. A
    /// sigil that landed with any other value would let that equation be
    /// satisfied for a key other than the one the sigil exposes.
    pub fn verify(&self, signature: &Signature) -> bool {
        let message = signing_message(&self.msg, self.anchor);
        if SECP256K1
            .verify_schnorr(&signature.0, &message, &self.pubkey.0)
            .is_err()
        {
            return false;
        }
        let r: [u8; 32] = signature.0.serialize()[..32].try_into().expect("32 bytes");
        let e = bip340_challenge(&r, &self.pubkey.to_bytes(), message.as_ref());
        signature.1 == SchnorrChallenge(e.to_be_bytes())
    }

    /// The nullifier this sigil spends: the nullified account state's ephemeral
    /// public key.
    pub fn nullifier(&self) -> Nullifier {
        Nullifier::from(self.pubkey)
    }

    /// This sigil's leaf in its block's sigil tree, as submitted by
    /// `publisher` — see [`inclusion_leaf`].
    pub fn inclusion_leaf(&self, publisher: &PublicKey) -> Digest {
        inclusion_leaf(&self.nullifier(), &self.msg, &self.sig, publisher)
    }

    /// The sigil's fixed-width canonical form, the unit a [`Bundle`] signature
    /// commits to (see [`bundle_signing_message`]):
    ///
    /// ```text
    /// nullifier ‖ cm(σ) ‖ anchor ‖ sig ‖ e   // 32 + 32 + 32 + 64 + 32 = 192 bytes
    /// ```
    ///
    /// Unlike [`Self::inclusion_leaf`] this includes the `anchor`: a publisher
    /// signs exactly what it received, whole.
    pub fn canonical_bytes(&self) -> [u8; SIGIL_BYTES] {
        let mut bytes = [0u8; SIGIL_BYTES];
        bytes[..32].copy_from_slice(&self.nullifier().0);
        bytes[32..64].copy_from_slice(&self.msg.0);
        bytes[64..96].copy_from_slice(&self.anchor);
        bytes[96..160].copy_from_slice(&self.sig.0.serialize());
        bytes[160..].copy_from_slice(&self.sig.1.to_bytes());
        bytes
    }
}

/// Bytes in a sigil's canonical form ([`Sigil::canonical_bytes`]).
pub const SIGIL_BYTES: usize = 32 + 32 + 32 + 64 + 32;

/// The block-tree leaf committing to a whole sigil *and its publisher* — the
/// spec's `(sigil, publisher)` tuple:
///
/// ```text
/// leaf = H(nullifier ‖ cm(σ) ‖ sig ‖ e ‖ publisher)   // 32+32+64+32+32 = 192 bytes
/// ```
///
/// **This preimage and its ordering are consensus format**: every node computes
/// the same leaf for the same sigil, and a verifier recomputes it from the four
/// components a server hands back with the proof paths (see
/// [`InclusionProof::verify`] /
/// [`InclusionResponse`](crate::vrpc::InclusionResponse)).
///
/// Binding the account-state commitment and the signature — the spec's
/// `H(sig, cm(σ))` — is what makes an inclusion proof say "*this transition*
/// was accepted" rather than merely "some nullifier existed", which is what a
/// future PCD needs to chain an account's history. Binding the `publisher` (the
/// x-only key that signed the [`Bundle`] carrying it, verified at ingest) is
/// what makes every accepted sigil cryptographically attributable — the basis
/// for fee attribution and for preconfirmation accountability.
///
/// The `anchor` is deliberately *not* a component: it is authenticated by the
/// sigil's own signature, which is bound here, but it is not something an
/// inclusion proof needs to re-open.
///
/// # Why one flat [`hash_bytes`] and not nested [`hash_pair`]s
///
/// All four components are fixed-width, so concatenating them is already
/// unambiguous — nesting would buy nothing and cost extra compressions.
/// [`hash_bytes`] additionally tags and length-prefixes the preimage, so a leaf
/// can never collide with a tree's internal node (see [`crate::hash`]).
pub fn inclusion_leaf(
    nullifier: &Nullifier,
    commitment: &AccountStateCommitment,
    signature: &Signature,
    publisher: &PublicKey,
) -> Digest {
    let mut preimage = [0u8; 192];
    preimage[..32].copy_from_slice(&nullifier.0);
    preimage[32..64].copy_from_slice(&commitment.0);
    preimage[64..128].copy_from_slice(&signature.0.serialize());
    preimage[128..160].copy_from_slice(&signature.1.to_bytes());
    preimage[160..].copy_from_slice(&publisher.to_bytes());
    hash_bytes(&preimage)
}

/// A **sigil bundle**: the unit a publisher writes to the DA layer — the sigils
/// it collected, annotated with its own identity and signed.
///
/// The spec: *"A bundle of sigils, each annotated with the ID of the publisher
/// who submitted it to the DA layer"*, and *"The publisher collects sigils into
/// bundles, and publishes them to the DA layer. It also signs these bundles."*
/// One publisher per bundle satisfies the per-sigil annotation without
/// repeating the key — a bundle has exactly one submitter.
///
/// # Verification policy
///
/// [`Self::verify`] checks `sig` under the **embedded** `publisher` key; ingest
/// rejects a bundle wholesale if it fails, exactly like an undecodable payload.
/// There is deliberately **no allowlist**: the DA layer is open, so consensus
/// cannot stop foreign publications. What the signature buys is that every
/// accepted sigil has a *cryptographically attributable* submitter — the
/// `(sigil, publisher)` leaf, fee attribution, and future preconf
/// accountability all need that and nothing more. A pinned-publisher
/// (permissioned) mode is a config option someone can add later.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bundle {
    /// The publishing identity: a BIP340 x-only key, distinct from both the DA
    /// funding key and the validator's root-signing key.
    pub publisher: PublicKey,
    pub sigils: Vec<Sigil>,
    /// BIP340 signature by `publisher` over [`bundle_signing_message`].
    pub sig: Signature,
}

/// The BIP340 message a publisher signs to attest a bundle: a 32-byte digest
/// over the canonical encoding
///
/// ```text
/// publisher ‖ count_le_u32 ‖ sigil_0 ‖ … ‖ sigil_{count-1}
/// //   32   ‖      4       ‖  192 each
/// ```
///
/// with each sigil in its [`Sigil::canonical_bytes`] form. **This layout is
/// protocol format.** The count is prefixed so a bundle's sigils cannot be
/// re-split or re-grouped under the same signature, and the publisher key is
/// inside the preimage so a signature cannot be lifted onto another identity.
pub fn bundle_signing_message(publisher: &PublicKey, sigils: &[Sigil]) -> Message {
    let mut preimage = Vec::with_capacity(36 + sigils.len() * SIGIL_BYTES);
    preimage.extend_from_slice(&publisher.to_bytes());
    preimage.extend_from_slice(&(sigils.len() as u32).to_le_bytes());
    for sigil in sigils {
        preimage.extend_from_slice(&sigil.canonical_bytes());
    }
    Message::from_digest(hash_bytes(&preimage))
}

impl Bundle {
    /// Sign `sigils` as `keypair`'s bundle.
    pub fn signed(keypair: &Keypair, sigils: Vec<Sigil>) -> Self {
        let publisher = PublicKey(XOnlyPublicKey::from_keypair(keypair).0);
        let message = bundle_signing_message(&publisher, &sigils);
        let sig = SECP256K1.sign_schnorr_no_aux_rand(&message, keypair);
        Self {
            publisher,
            sig: signature_with_challenge(sig, keypair, &message),
            sigils,
        }
    }

    /// Whether the bundle is signed by the publisher it names. A tampered
    /// sigil, a swapped publisher byte, or a forged signature all fail here.
    pub fn verify(&self) -> bool {
        SECP256K1
            .verify_schnorr(
                &self.sig.0,
                &bundle_signing_message(&self.publisher, &self.sigils),
                &self.publisher.0,
            )
            .is_ok()
    }
}

/// Serialise a bundle for publication on the DA layer.
pub fn encode_bundle(bundle: &Bundle) -> Vec<u8> {
    crate::wire::encode(bundle)
}

/// Deserialise a DA-layer payload back into a bundle; `None` unless `bytes` is
/// exactly one bincode-encoded bundle with no trailing data. **Does not check
/// the signature** — see [`Bundle::verify`], which ingest applies.
pub fn decode_bundle(bytes: &[u8]) -> Option<Bundle> {
    crate::wire::decode_exact(bytes)
}

/// Inclusion of a whole sigil in ledger history, against a committed
/// [`StateRoot`]: the record fields are the block-tree leaf's preimage
/// ([`inclusion_leaf`]), `block_proof` places that leaf in its block's sigil
/// tree, and `block` authenticates the tree's root at the block's history
/// ordinal — so the proof attests *which transition* landed, *who submitted
/// it*, and *in which block*. Tampering with any component — even leaving the
/// nullifier and the paths untouched — makes [`Self::verify`] fail.
#[derive(Debug, Clone)]
pub struct InclusionProof {
    pub nullifier: Nullifier,
    /// The account-state commitment the accepted sigil produced.
    pub commitment: AccountStateCommitment,
    /// The signature authorising it.
    pub signature: Signature,
    /// The publisher whose signed bundle carried it onto the DA layer.
    pub publisher: PublicKey,
    /// Path from the record's leaf to `block.sigil_root`.
    pub block_proof: block_tree::BlockTreeProof,
    /// The accepting block, authenticated against `root`.
    pub block: BlockCommitment,
    pub root: StateRoot,
}

impl InclusionProof {
    pub fn verify(&self) -> bool {
        let leaf = inclusion_leaf(
            &self.nullifier,
            &self.commitment,
            &self.signature,
            &self.publisher,
        );
        block_tree::verify(&self.block.sigil_root, &leaf, &self.block_proof)
            && self.block.verify(&self.root.digest())
    }
}

impl Claim for Sigil {
    type Resource = ID;
    // Open question (maintainer): `Validator` as the sigil's `State` may be
    // the wrong fit — part of the deliberately kept trait seam, revisit there.
    type State = Validator;

    type UniquenessProof = HistoricalNonInclusion;
    type UniquenessProofAux = PublicKey;

    type ValidityProof = Signature;
    type SerialNumber = PublicKey;

    type InclusionProof = InclusionProof;
}

impl PrivateKey {
    /// Sign an account-state commitment anchored to `anchor` (the most recent
    /// [`StateRoot::digest`] before publication), producing the [`Sigil`]
    /// that carries the nullifier (this key's x-only pubkey), the commitment,
    /// the anchor, and the Schnorr signature over the commitment + anchor.
    pub fn sign_account_state(
        &self,
        account_state_commitment: &AccountStateCommitment,
        anchor: Digest,
    ) -> Sigil {
        let message = signing_message(account_state_commitment, anchor);
        let sig = SECP256K1.sign_schnorr_no_aux_rand(&message, &self.keypair());
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *account_state_commitment,
            anchor,
            sig: signature_with_challenge(sig, &self.keypair(), &message),
        }
    }

    /// As [`Self::sign_account_state`], but with the nonce `k` the spent
    /// account state committed to, rather than BIP340's message-derived one
    /// (see `schnorr_sig::sign_with_custom_nonce`). The signature is an ordinary BIP340
    /// signature either way — only the nonce's provenance differs.
    ///
    /// Used for an account's **first** transition, the one whose proof ties
    /// the derived genesis scalar to the published point via `k + e·x = s`;
    /// that relation binds only if `k` was committed in advance. Later
    /// transitions need no such tie and use
    /// [`Self::sign_account_state`].
    ///
    /// `k` must sign exactly one message under this key: two signatures
    /// sharing a nonce reveal the key. The wallet gets that by drawing a fresh
    /// `k` for every genesis attempt, since nothing outside it has pinned the
    /// genesis state's commitment (see
    /// `Wallet::send`).
    pub fn sign_account_state_with_nonce(
        &self,
        account_state_commitment: &AccountStateCommitment,
        anchor: Digest,
        nonce: &SecretKey,
    ) -> Sigil {
        let message = signing_message(account_state_commitment, anchor);
        let sig = sign_with_custom_nonce(&message, &self.keypair(), &nonce.secret_bytes());
        Sigil {
            pubkey: self.derive_pubkey(),
            msg: *account_state_commitment,
            anchor,
            sig: signature_with_challenge(sig, &self.keypair(), &message),
        }
    }
}

/// A publisher's **protocol identity**: the BIP340 key it signs published
/// bundles with (see [`Bundle`]).
///
/// Distinct from both of the other keys in play — the DA layer's *funding* key
/// (which signs the Bitcoin transaction and is pure plumbing) and the
/// [`ValidatorKey`](crate::ledger::ValidatorKey) (which signs state roots for
/// clients). A node may hold all three.
#[derive(Clone)]
pub struct PublisherKey(Keypair);

impl PublisherKey {
    pub fn new(secret: SecretKey) -> Self {
        Self(Keypair::from_secret_key(SECP256K1, &secret))
    }

    /// The x-only public key that identifies this publisher on the DA layer —
    /// what ingest attributes accepted sigils to.
    pub fn public(&self) -> PublicKey {
        PublicKey(XOnlyPublicKey::from_keypair(&self.0).0)
    }

    /// Sign `sigils` into a publishable [`Bundle`].
    pub fn sign(&self, sigils: Vec<Sigil>) -> Bundle {
        Bundle::signed(&self.0, sigils)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{publisher_key, sigil, test_publisher};

    /// A sigil verifies only with the challenge BIP340 derives for its
    /// signature: the `(R, s)` pair alone is not enough, since the carried
    /// `e` is what the Initialise relation reads.
    #[test]
    fn a_sigil_carrying_another_challenge_does_not_verify() {
        let mut s = sigil(1);
        assert!(s.verify(&s.sig));
        s.sig.1.0[0] ^= 1;
        assert!(!s.verify(&s.sig));
    }

    #[test]
    fn the_inclusion_leaf_binds_every_component() {
        let (a, b) = (sigil(1), sigil(2));
        let p = test_publisher().public();
        let leaf = a.inclusion_leaf(&p);
        assert_eq!(leaf, inclusion_leaf(&a.nullifier(), &a.msg, &a.sig, &p));

        // Each of the four components moves the leaf on its own — a proof for
        // one sigil can never be re-presented as a proof for another, nor
        // re-attributed to a different publisher.
        assert_ne!(leaf, inclusion_leaf(&b.nullifier(), &a.msg, &a.sig, &p));
        assert_ne!(leaf, inclusion_leaf(&a.nullifier(), &b.msg, &a.sig, &p));
        assert_ne!(leaf, inclusion_leaf(&a.nullifier(), &a.msg, &b.sig, &p));
        assert_ne!(
            leaf,
            inclusion_leaf(&a.nullifier(), &a.msg, &a.sig, &publisher_key(9).public())
        );

        // The components are fixed-width, so the flat concatenation is
        // unambiguous.
        let mut msg = a.msg;
        msg.0[0] ^= 1;
        assert_ne!(inclusion_leaf(&a.nullifier(), &msg, &a.sig, &p), leaf);
    }

    #[test]
    fn bundles_round_trip_and_verify_under_their_named_publisher() {
        let key = test_publisher();
        let bundle = key.sign(vec![sigil(1), sigil(2)]);
        assert!(bundle.verify());
        assert_eq!(bundle.publisher, key.public());

        // Across the wire, unchanged.
        let wire = decode_bundle(&encode_bundle(&bundle)).unwrap();
        assert_eq!(wire, bundle);
        assert!(wire.verify());

        // Trailing bytes are not a bundle.
        let mut padded = encode_bundle(&bundle);
        padded.push(0);
        assert!(decode_bundle(&padded).is_none());
    }

    #[test]
    fn bundle_signatures_reject_tampering() {
        let key = test_publisher();
        let bundle = key.sign(vec![sigil(1), sigil(2)]);

        // A swapped-in sigil...
        let mut tampered = bundle.clone();
        tampered.sigils[1] = sigil(3);
        assert!(!tampered.verify());

        // ...a dropped one (the count is in the preimage, so a bundle's sigils
        // cannot be re-split or re-grouped under the same signature)...
        let mut tampered = bundle.clone();
        tampered.sigils.pop();
        assert!(!tampered.verify());

        // ...a reordering...
        let mut tampered = bundle.clone();
        tampered.sigils.reverse();
        assert!(!tampered.verify());

        // ...a relabelled publisher (the key is inside the preimage, so a
        // signature cannot be lifted onto another identity)...
        let mut tampered = bundle.clone();
        tampered.publisher = publisher_key(9).public();
        assert!(!tampered.verify());

        // ...and a signature borrowed from a different bundle.
        let mut tampered = bundle.clone();
        tampered.sig = key.sign(vec![sigil(7)]).sig;
        assert!(!tampered.verify());

        // A bundle signed by a *different* publisher over the same sigils is
        // valid — attribution is cryptographic, not an allowlist.
        let other = publisher_key(9).sign(bundle.sigils.clone());
        assert!(other.verify());
        assert_ne!(other.publisher, bundle.publisher);
    }
}
