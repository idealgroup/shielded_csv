//! Root attestation: the permissioned iteration's stand-in for consensus.
//!
//! A [`ValidatorKey`] signs [`StateRoot`]s with its service key
//! ([`crate::xmss`]) and a client pins that key's 49-byte public key.
//! A signature is over the root together with the identity of the network
//! whose root it is ([`NetworkId`]), so it says "this network's ledger has
//! had this root" and verifies for no other network. One key may sign for
//! several: two deployments sharing the demo key, or one deployment whose
//! ledger was reset and started over. A client checks a signature under the
//! identity it is configured with, so a root signed for another history is
//! not an attested root to it.
//!
//! Nothing else in the system carries a validator signature: proofs served by
//! a vRPC or an archive are hash-only and name the root they verify under,
//! and a client asks a validator to attest that exact root
//! ([`ValidatorKey::attest`]) before relying on it. What the rest of the
//! system sees of that check is an [`AttestedRoot`]. Everything that exists
//! only because roots are signed lives here, so the permissionless direction
//! replaces this module with a chain-state proof and leaves the proof
//! services' messages unchanged.
//!
//! The validator signs with one service key ([`crate::xmss`]): roots in
//! every mode, and under validator sequencing blocks and inclusion receipts
//! too (idealgroup/shielded_csv#318, "leanXMSS signatures"). The key's
//! leaves are split by duty ([`Duties`]), each duty signing through its own
//! signer and durable store, so no duty's use reaches another's leaves.

use std::ops::Range;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::claim::sigil::{PublishedSigil, Tag, block_body_digest};
use crate::hash::{Digest, hash};
use crate::ledger::{Ledger, SigilStore, StateRoot};
use crate::parameters::{Consensus, NetworkId};
use crate::resource::id::tag;
use crate::xmss::{self, KeyError, LeafStore, SignError};

/// The message a validator's service key signs to attest `root` as a root
/// of `network`'s ledger: the tagged hash
///
/// ```text
/// H(0x2d ‖ network ‖ root)   // 1 + 32 + 32 = 65 bytes
/// ```
///
/// under [`tag::ROOT_MESSAGE`], signed as it is
/// (idealgroup/shielded_csv#318, "leanXMSS signatures"). The identity inside
/// the preimage is what keeps a signature from being carried to another
/// network, and the tag keeps the message apart from every other one the
/// key signs. **Protocol format.**
pub fn root_digest(network: &NetworkId, root: &StateRoot) -> Digest {
    hash(tag::ROOT_MESSAGE, &[&network.0, &root.digest()])
}

/// The message a validator's service key signs for a block it sequenced,
/// under validator sequencing: the tagged hash
///
/// ```text
/// H(0x13 ‖ network ‖ ordinal_le64 ‖ body_digest ‖ root)   // 1 + 32 + 8 + 32 + 32 = 105 bytes
/// ```
///
/// under [`tag::BLOCK_MESSAGE`], where `network` is the identity of the
/// validator's network ([`NetworkId`]), `body_digest` is the digest of the
/// block's sigils as their anchor groups ([`block_body_digest`]: no account
/// aggregate, which only the batch carrying the block holds) and `root` is
/// the ledger root right after the block (#318, "Sigil bundle").
/// **Protocol format.**
///
/// It is the validator's whole statement about the block, and the only
/// signature over it: its network, its place in the history, its sigils,
/// and the root they lead to. Under validator sequencing the validator is
/// also the block's publisher, the service the ledger leaves attribute its
/// sigils to; the network identity binds that key ([`NetworkId::derive`]),
/// so the message needs no publisher field of its own. Everything in it
/// travels with the block in a batch, so a node checks the signature as it
/// reads the block, before it has the blocks ahead of it. The ordinal a
/// batch states is then the validator's word, not the poster's.
pub fn block_digest(
    network: &NetworkId,
    ordinal: u64,
    sigils: &[PublishedSigil],
    root: &StateRoot,
) -> Digest {
    hash(
        tag::BLOCK_MESSAGE,
        &[
            &network.0,
            &ordinal.to_le_bytes(),
            &block_body_digest(sigils),
            &root.digest(),
        ],
    )
}

/// The block duty's signing slot for `ordinal` on `network`: one block a
/// slot ([`LeafStore`]). Signer state, not a protocol format; its preimage
/// is shorter than any [`block_digest`]'s.
fn block_slot(network: &NetworkId, ordinal: u64) -> Digest {
    hash(tag::BLOCK_MESSAGE, &[&network.0, &ordinal.to_le_bytes()])
}

/// The root duty's signing slot for the root at leaf count `n` on
/// `network`: one root a count, so the key never attests two histories
/// that part at `n` ([`ValidatorKey::attest`]). Signer state, not a protocol
/// format; its preimage is shorter than any [`root_digest`]'s.
fn root_slot(network: &NetworkId, n: u64) -> Digest {
    hash(tag::ROOT_MESSAGE, &[&network.0, &n.to_le_bytes()])
}

/// Whether `signature` is `validator`'s over the block at `ordinal` holding
/// `sigils` and reaching `root`, on the network `network`
/// ([`ValidatorKey::sign_block`]).
pub fn verify_block(
    validator: &xmss::PublicKey,
    network: &NetworkId,
    ordinal: u64,
    sigils: &[PublishedSigil],
    root: &StateRoot,
    signature: &xmss::Signature,
) -> bool {
    xmss::verify(
        validator,
        &block_digest(network, ordinal, sigils, root),
        signature,
    )
}

/// Whether `receipt` is `validator`'s inclusion receipt for the pair
/// `(d, t)`: its service signature over
/// [`xmss::receipt_digest`]`(service_id, d, t)` (#318, "Receipt"). Under
/// validator sequencing only; an L1 publisher's receipts are its BIP340
/// ones ([`crate::claim::sigil::verify_receipt`]).
pub fn verify_receipt(
    validator: &xmss::PublicKey,
    d: &Digest,
    t: &Tag,
    receipt: &xmss::Signature,
) -> bool {
    xmss::verify(
        validator,
        &xmss::receipt_digest(&validator.service_id(), d, t),
        receipt,
    )
}

/// The validator service key's leaves by duty, fixed by the key's active
/// range alone: its first quarter signs roots, its second blocks, and its
/// second half receipts. Disjoint, so no duty's use exhausts another's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duties {
    pub roots: Range<u64>,
    pub blocks: Range<u64>,
    pub receipts: Range<u64>,
}

impl Duties {
    /// The split of `active`; [`KeyError::Range`] when a quarter of it is
    /// no leaf.
    pub fn of(active: Range<u64>) -> Result<Self, KeyError> {
        let quarter = (active.end.saturating_sub(active.start)) / 4;
        if quarter == 0 {
            return Err(KeyError::Range);
        }
        let (blocks, receipts) = (active.start + quarter, active.start + 2 * quarter);
        Ok(Self {
            roots: active.start..blocks,
            blocks: blocks..receipts,
            receipts: receipts..active.end,
        })
    }
}

/// The durable record of one duty's leaves: the node's file
/// (`glass_node::validator::FileLeafStore`), or memory in tests.
pub type DutyStore = Box<dyn LeafStore<Error = std::io::Error> + Send>;

/// One store a duty, each opened at that duty's [`Duties`] range, and the
/// root duty's [`Checkpoints`].
pub struct DutyStores {
    pub roots: DutyStore,
    pub blocks: DutyStore,
    pub receipts: DutyStore,
    pub checkpoints: Box<dyn Checkpoints>,
}

/// The root of the highest leaf count the root duty has allowed on one
/// network: the count and the root's [`root_digest`]. Every root the key
/// signs there lies on the history through it ([`ValidatorKey::attest`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    pub n: u64,
    pub message: Digest,
}

/// The root duty's [`Checkpoint`], one a network, durable once `set`
/// returns (`glass_node::validator::FileCheckpoints`), or memory in tests.
pub trait Checkpoints: Send {
    fn get(&self, network: &NetworkId) -> Option<Checkpoint>;
    fn set(&mut self, network: &NetworkId, checkpoint: Checkpoint) -> std::io::Result<()>;
}

/// Why a duty did not sign: its range is used up, its store failed, or
/// (blocks) its slot holds another block ([`SignError`]).
pub type DutyError = SignError<std::io::Error>;

/// Why a root was not attested.
#[derive(Debug)]
pub enum RootError {
    /// The ledger has not had the root.
    Unknown,
    /// The ledger's root at the network's [`Checkpoint`] count is another
    /// root: it is another history than the one the key has signed.
    Forked,
    /// The ledger has not reached the network's [`Checkpoint`] count, so
    /// whether it is the history the key has signed is not yet known.
    Behind,
    /// The root signer did not sign, or the checkpoint could not be stored.
    Sign(DutyError),
}

impl std::fmt::Display for RootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => f.write_str("the ledger has not had the root"),
            Self::Forked => f.write_str("the ledger is not the history this key has signed"),
            Self::Behind => f.write_str("the ledger has not reached the root this key last signed"),
            Self::Sign(e) => write!(f, "the root signer did not sign: {e}"),
        }
    }
}

impl std::error::Error for RootError {}

type Signer = Mutex<xmss::Signer<DutyStore>>;

/// A validator's key (the permissioned iteration: the validator signs each
/// root it publishes; the permissionless direction replaces the signature
/// with a chain-state proof): one service key, signing each duty through
/// its own signer over its [`Duties`] range. One a process: each signer
/// owns its leaf store, so it is shared, never cloned.
pub struct ValidatorKey {
    service: xmss::PublicKey,
    roots: Signer,
    blocks: Signer,
    receipts: Signer,
    /// Taken before `roots`, held across the check and the signature.
    checkpoints: Mutex<Box<dyn Checkpoints>>,
}

impl ValidatorKey {
    /// The validator with service key `service`, each duty signing through
    /// its store in `stores`, opened at that duty's range of
    /// [`Duties::of`] the key's active range. The duties share the key's
    /// upper tree and its bottom subtrees ([`xmss::ServiceSecretKey::share`]),
    /// so duties signing in one subtree build it once.
    pub fn new(service: xmss::SecretKey, stores: DutyStores) -> Result<Self, KeyError> {
        let duties = Duties::of(service.active())?;
        let signer = |key, range, store| xmss::Signer::new(key, range, store).map(Mutex::new);
        Ok(Self {
            service: service.public_key(),
            blocks: signer(service.share(), duties.blocks, stores.blocks)?,
            receipts: signer(service.share(), duties.receipts, stores.receipts)?,
            roots: signer(service, duties.roots, stores.roots)?,
            checkpoints: Mutex::new(stores.checkpoints),
        })
    }

    /// The validator's service key: the identity a client pins a
    /// [`SignedRoot`] against, and under validator sequencing the key its
    /// blocks and receipts verify under.
    pub fn service_key(&self) -> xmss::PublicKey {
        self.service
    }

    /// Sign `root` only if `ledger` has had it: the current root or an
    /// earlier one in its history ([`RootError::Unknown`] otherwise), so a
    /// signature states that the validator's own ledger passed through
    /// `root`, not that `root` is its tip. The signature is made under the
    /// ledger's own network identity ([`Ledger::network`]), in the slot of
    /// the root's leaf count.
    ///
    /// One history a network: `ledger` must have the network's
    /// [`Checkpoint`] root at its count ([`RootError::Forked`] for another
    /// root there, [`RootError::Behind`] before the count). The leaf is
    /// reserved next, which refuses an exhausted or taken slot, then the
    /// checkpoint moves to `root` when it is later, durably, and only then
    /// is the signature made. A ledger rebuilt after a reorganisation
    /// deeper than its scan trail then gets no signature at any count, and
    /// every root signed lies on the history through the checkpoint
    /// (docs/consensus.md, "The validator key").
    pub fn attest<S: SigilStore>(
        &self,
        ledger: &Ledger<S>,
        root: &StateRoot,
    ) -> Result<SignedRoot, RootError> {
        let n = ledger
            .history_leaf_count_of(&root.digest())
            .ok_or(RootError::Unknown)?;
        let network = ledger.network();
        let mut checkpoints = self
            .checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = checkpoints.get(&network);
        if let Some(held) = held {
            let passed = ledger.ledger_ref_at(held.n).ok_or(RootError::Behind)?;
            if root_digest(&network, &StateRoot::of(&passed)) != held.message {
                return Err(RootError::Forked);
            }
        }
        let message = root_digest(&network, root);
        let mut roots = lock(&self.roots);
        let leaf = (roots.reserve(&root_slot(&network, n), &message)).map_err(RootError::Sign)?;
        if held.is_none_or(|held| held.n < n) {
            (checkpoints.set(&network, Checkpoint { n, message }))
                .map_err(|e| RootError::Sign(SignError::Store(e)))?;
        }
        let signature = roots.resume(leaf, &message).map_err(RootError::Sign)?;
        Ok(SignedRoot {
            root: *root,
            validator: self.service,
            signature,
        })
    }

    /// The inclusion receipt for the pair `(d, t)` under validator
    /// sequencing: the promise that consensus will accept it, over
    /// [`xmss::receipt_digest`] (#318, "Receipt"), verified with
    /// [`verify_receipt`]. The caller signs only a pair it has admitted.
    /// Each distinct pair takes a leaf of the receipt duty, however many
    /// share a nullifier; the same pair again is the same bytes and no
    /// leaf. Refused once the receipt duty is used up, which leaves roots
    /// and blocks signing.
    pub fn receipt(&self, d: &Digest, t: &Tag) -> Result<xmss::Signature, DutyError> {
        let message = xmss::receipt_digest(&self.service.service_id(), d, t);
        lock(&self.receipts).sign(&message, &message)
    }

    /// Sign the block at `ordinal`, holding `sigils` (in publication order)
    /// and reaching `root`, on the network `network` ([`block_digest`]).
    /// One block an ordinal (#318, "Signing state"): the block signed there
    /// before is signed again at its leaf with the same bytes, and any other
    /// is [`SignError::Taken`], after a restart too.
    /// The caller is the ledger sequencing it ([`Ledger::sequence_block`]);
    /// tests sign blocks no ledger made.
    pub(crate) fn sign_block(
        &self,
        network: &NetworkId,
        ordinal: u64,
        sigils: &[PublishedSigil],
        root: &StateRoot,
    ) -> Result<xmss::Signature, DutyError> {
        lock(&self.blocks).sign(
            &block_slot(network, ordinal),
            &block_digest(network, ordinal, sigils, root),
        )
    }

    /// Whether the block duty's store holds the block at `ordinal` on
    /// `network`: its record, read without reserving a leaf. A ledger
    /// holding a block this key signed that its store does not is a store
    /// behind its key's history (docs/consensus.md, "The validator key").
    pub fn holds_block(&self, network: &NetworkId, ordinal: u64) -> bool {
        (lock(&self.blocks).store())
            .leaf_in(&block_slot(network, ordinal))
            .is_some()
    }

    /// `root` signed for tests: a root no ledger had, so with no leaf count,
    /// in the slot of its own message.
    #[cfg(any(test, feature = "testing"))]
    pub fn attest_for_testing(
        &self,
        network: &NetworkId,
        root: StateRoot,
    ) -> Result<SignedRoot, DutyError> {
        let message = root_digest(network, &root);
        let signature = lock(&self.roots).sign(&message, &message)?;
        Ok(SignedRoot {
            root,
            validator: self.service,
            signature,
        })
    }

    /// [`Self::sign_block`] for tests outside this crate: a block no ledger
    /// sequenced.
    #[cfg(any(test, feature = "testing"))]
    pub fn sign_block_for_testing(
        &self,
        network: &NetworkId,
        ordinal: u64,
        sigils: &[PublishedSigil],
        root: &StateRoot,
    ) -> Result<xmss::Signature, DutyError> {
        self.sign_block(network, ordinal, sigils, root)
    }

    /// The bottom subtrees the duties sign in next, each once
    /// ([`xmss::ServiceSigner::subtrees`]): what a node keeps built ahead.
    pub fn subtrees(&self) -> Vec<u64> {
        let mut subtrees: Vec<u64> = [&self.roots, &self.blocks, &self.receipts]
            .into_iter()
            .flat_map(|signer| lock(signer).subtrees())
            .collect();
        subtrees.sort_unstable();
        subtrees.dedup();
        subtrees
    }

    /// The leaves each duty signs with.
    pub fn duties(&self) -> Duties {
        Duties {
            roots: lock(&self.roots).range(),
            blocks: lock(&self.blocks).range(),
            receipts: lock(&self.receipts).range(),
        }
    }
}

fn lock(signer: &Signer) -> std::sync::MutexGuard<'_, xmss::Signer<DutyStore>> {
    signer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A [`StateRoot`] with the validator's service signature over it and
/// the network it is a root of, so a client can trust a root fetched from an
/// untrusted RPC by checking the signature against the validator's known
/// public key and its own network identity. The identity is not carried: a
/// client supplies the one it is configured with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRoot {
    pub root: StateRoot,
    pub validator: xmss::PublicKey,
    pub signature: xmss::Signature,
}

impl SignedRoot {
    /// Whether `signature` is a valid attestation by `validator` of `root`
    /// as a root of `network`'s ledger. The caller must *additionally* check
    /// `validator` is the validator it expects — a valid signature by an
    /// unknown key proves nothing.
    pub fn verify(&self, network: &NetworkId) -> bool {
        xmss::verify(
            &self.validator,
            &root_digest(network, &self.root),
            &self.signature,
        )
    }

    /// The attested [`StateRoot`], but only if this root is signed by *exactly*
    /// `expected_validator`, as a root of `network`'s ledger, and the
    /// signature verifies (a valid signature by any other key, or made for
    /// any other network, proves nothing). `None` otherwise.
    pub fn checked_root(
        &self,
        expected_validator: &xmss::PublicKey,
        network: &NetworkId,
    ) -> Option<StateRoot> {
        (self.validator == *expected_validator && self.verify(network)).then_some(self.root)
    }

    /// This root as one `expected_validator` attested for `network`, or
    /// `None` unless [`Self::checked_root`] passes.
    pub fn attested(
        &self,
        expected_validator: &xmss::PublicKey,
        network: &NetworkId,
    ) -> Option<AttestedRoot> {
        self.checked_root(expected_validator, network)
            .map(AttestedRoot)
    }
}

/// A validator's answer to a request for a root's signature: the
/// [`SignedRoot`], with the consensus and DA marker its ledger runs. A
/// signature is worth something only to a party on the validator's network,
/// and verifies only under that network's identity. The two labels are not
/// signed and decide nothing: a client compares `consensus` with its own
/// first so that a mismatch is reported as one, and a node relaying the
/// signature compares `marker` too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootAttestation {
    pub signed: SignedRoot,
    pub consensus: Consensus,
    pub marker: String,
}

/// A proof service's response, with the consensus the serving node's ledger
/// runs and the validator's signature over the root it verifies under when
/// the service has it: a vRPC or archive serves hash-only proofs, but may
/// relay the signature so a client is spared the round trip to the
/// validator. A proof from a node on another consensus is over another
/// network's history, so a client compares `consensus` with its own before
/// anything else. The `consensus` label is not signed and decides nothing
/// beyond that report. The relay is a convenience, not evidence: a client
/// checks the signature against the key it pins and its own network identity
/// exactly as one it fetched itself, and fetches itself when none comes. This lives here, not with the proof
/// types, so removing signatures removes the attested response and leaves
/// the proofs unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestedResponse<T> {
    pub response: T,
    pub consensus: Consensus,
    pub attestation: Option<SignedRoot>,
}

/// A [`StateRoot`] with a verified signature by the key its maker checked it
/// against, made for the network its maker checked it under: what a client
/// holds before relying on a proof that verifies under that root. Only [`SignedRoot::attested`] makes one, so code that
/// takes it never handles a signature or a key.
///
/// The type cannot know which key a client pins or which network it is on.
/// That the key and the identity checked are the client's own is the maker's
/// responsibility; the wallet's only maker is
/// `glass_wallet::validator::ValidatorClient`, which is built with both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttestedRoot(StateRoot);

impl AttestedRoot {
    pub fn root(&self) -> StateRoot {
        self.0
    }
}

#[cfg(test)]
mod vectors;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claim::sigil::Sigil;
    use crate::ledger::{LedgerConfig, Pruned};
    use crate::testing::{bundle, sigil, validator_key};

    /// A receipt verifies under the validator's service key for its own
    /// pair alone. Two pairs under one nullifier each take a leaf and both
    /// verify; a pair signed again is the same bytes at the same leaf.
    /// Once the receipt duty runs out, receipts are refused and blocks and
    /// roots still sign.
    #[test]
    fn receipts_take_a_leaf_a_pair_and_run_out_alone() {
        let key = validator_key(1);
        let duties = key.duties();
        let service = key.service_key();
        let (d, t, t2) = ([1; 32], [2; 16], [3; 16]);
        let receipt = key.receipt(&d, &t).unwrap();
        assert_eq!(u64::from(receipt.leaf()), duties.receipts.start);
        assert!(verify_receipt(&service, &d, &t, &receipt));
        assert!(!verify_receipt(&service, &d, &t2, &receipt));
        assert!(!verify_receipt(
            &validator_key(2).service_key(),
            &d,
            &t,
            &receipt
        ));
        // Under one nullifier `d` is fixed by the account: another MAC.
        let second = key.receipt(&d, &t2).unwrap();
        assert_eq!(second.leaf(), receipt.leaf() + 1);
        assert!(verify_receipt(&service, &d, &t2, &second));
        assert_eq!(key.receipt(&d, &t).unwrap(), receipt);
        for i in 2..duties.receipts.end - duties.receipts.start {
            let mut t = [0xaa; 16];
            t[..8].copy_from_slice(&i.to_le_bytes());
            assert!(key.receipt(&d, &t).is_ok());
        }
        assert!(matches!(
            key.receipt(&d, &[99; 16]),
            Err(SignError::Exhausted)
        ));
        assert_eq!(key.receipt(&d, &t).unwrap(), receipt);
        let network = NetworkId::unbound();
        let block = key
            .sign_block(&network, 1, &[], &StateRoot([1; 32]))
            .unwrap();
        assert_eq!(u64::from(block.leaf()), duties.blocks.start);
        assert_eq!(
            key.attest_for_testing(&network, StateRoot([1; 32]))
                .unwrap()
                .signature
                .leaf(),
            0
        );
    }

    /// A block signs once at its ordinal: the same block again is the same
    /// bytes at the same leaf, and another block at that ordinal is refused,
    /// while the next ordinal takes the next leaf.
    #[test]
    fn a_block_signs_once_at_its_ordinal() {
        let key = validator_key(5);
        let network = NetworkId([1; 32]);
        let body = [sigil(1).published()];
        let first = key
            .sign_block(&network, 3, &body, &StateRoot([2; 32]))
            .unwrap();
        assert_eq!(
            key.sign_block(&network, 3, &body, &StateRoot([2; 32]))
                .unwrap(),
            first
        );
        assert!(matches!(
            key.sign_block(&network, 3, &body, &StateRoot([3; 32])),
            Err(SignError::Taken)
        ));
        assert!(matches!(
            key.sign_block(&network, 3, &[sigil(2).published()], &StateRoot([2; 32])),
            Err(SignError::Taken)
        ));
        let next = key
            .sign_block(&network, 4, &body, &StateRoot([3; 32]))
            .unwrap();
        assert_eq!(u64::from(first.leaf()), key.duties().blocks.start);
        assert_eq!(next.leaf(), first.leaf() + 1);
        // The same ordinal on another network is another slot.
        assert!(
            key.sign_block(&NetworkId([2; 32]), 3, &body, &StateRoot([3; 32]))
                .is_ok()
        );
    }

    /// A root signs at one leaf however often it is served, with the same
    /// bytes; a new root takes the next leaf. Once the root duty's leaves
    /// are used up the refusal is typed, and the leaves stayed inside the
    /// root duty's range, apart from the blocks' and receipts'.
    #[test]
    fn a_root_uses_one_leaf_and_the_root_range_runs_out_alone() {
        let key = validator_key(5);
        let network = NetworkId::unbound();
        let duties = Duties::of(crate::testing::TEST_SERVICE_LEAVES).unwrap();
        assert_eq!(key.duties(), duties);
        assert_eq!(
            (duties.roots.end, duties.blocks.end, duties.receipts),
            (128, 256, 256..512)
        );
        let first = key
            .attest_for_testing(&network, StateRoot([1; 32]))
            .unwrap();
        assert_eq!(
            key.attest_for_testing(&network, StateRoot([1; 32]))
                .unwrap(),
            first
        );
        assert_eq!(first.signature.leaf(), 0);
        for (leaf, byte) in (1..128).zip(2..) {
            let signed = key
                .attest_for_testing(&network, StateRoot([byte; 32]))
                .unwrap();
            assert_eq!(signed.signature.leaf(), leaf);
            assert!(signed.verify(&network));
        }
        assert!(matches!(
            key.attest_for_testing(&network, StateRoot([200; 32])),
            Err(SignError::Exhausted)
        ));
        // A root signed before is still served from its leaf.
        assert_eq!(
            key.attest_for_testing(&network, StateRoot([1; 32]))
                .unwrap(),
            first
        );
        assert_eq!(Duties::of(0..3), Err(KeyError::Range));
    }

    /// #318's root attestation: its digest is this root's under the
    /// vector's network, and the vector's signature is a [`SignedRoot`]
    /// under the vector's validator key, refused under another key or
    /// tampered.
    #[test]
    fn the_upstream_root_attestation_verifies_as_a_signed_root() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../docs/spec/leanxmss-primitive-vectors.json"
        ))
        .unwrap();
        let bytes = |value: &serde_json::Value| hex::decode(value.as_str().unwrap()).unwrap();
        let digest = |value: &serde_json::Value| -> Digest { bytes(value).try_into().unwrap() };
        let key = |role: &str| {
            xmss::PublicKey::from_bytes(&bytes(&vectors["service_keys"][role]["public_key"]))
                .unwrap()
        };
        let case = &vectors["validator_sequencing"]["root_attestation"];
        let network = NetworkId(digest(&vectors["network_id"]));
        let root = StateRoot(crate::ledger::tree::bound_root(
            &digest(&case["raw_history_root"]),
            case["leaf_count"].as_u64().unwrap(),
        ));
        assert_eq!(root.digest(), digest(&case["bound_root"]));
        assert_eq!(
            root_digest(&network, &root),
            digest(&case["message_digest"])
        );
        let signed = SignedRoot {
            root,
            validator: key("validator"),
            signature: xmss::Signature::from_bytes(&bytes(&case["signature"])).unwrap(),
        };
        assert_eq!(signed.checked_root(&key("validator"), &network), Some(root));
        assert_eq!(signed.checked_root(&key("bridge_ack"), &network), None);
        let other = SignedRoot {
            validator: key("bridge_ack"),
            ..signed.clone()
        };
        assert!(!other.verify(&network));
        let mut tampered = bytes(&case["signature"]);
        tampered[30] ^= 1;
        let tampered = SignedRoot {
            signature: xmss::Signature::from_bytes(&tampered).unwrap(),
            ..signed
        };
        assert!(!tampered.verify(&network));
    }

    /// The block message is protocol format, so it is pinned. A block
    /// signature verifies for one network, ordinal, body and root under one
    /// key, and is not a root signature.
    #[test]
    fn a_block_signature_binds_ordinal_body_and_root() {
        let key = validator_key(5);
        let published = |sigils: &[Sigil]| {
            let mut sigils = sigils.to_vec();
            sigils.sort_by_key(crate::claim::sigil::publication_order);
            sigils.iter().map(Sigil::published).collect::<Vec<_>>()
        };
        let body = published(&[sigil(1), sigil(2)]);
        let root = StateRoot([2; 32]);
        let network = NetworkId([1; 32]);
        let signature = key.sign_block(&network, 7, &body, &root).unwrap();
        let verifies = |ordinal, body: &[PublishedSigil], root: &StateRoot| {
            verify_block(
                &key.service_key(),
                &network,
                ordinal,
                body,
                root,
                &signature,
            )
        };
        assert!(verifies(7, &body, &root));
        // Another network's block: the same one under another identity,
        // as another consensus version or DA marker gives.
        let consensus = Consensus::new(100, 200);
        let newer = Consensus {
            version: consensus.version + 1,
            ..consensus
        };
        let ours = NetworkId::derive(&consensus, "5c06", None, None);
        let own = key.sign_block(&ours, 7, &body, &root).unwrap();
        assert!(verify_block(
            &key.service_key(),
            &ours,
            7,
            &body,
            &root,
            &own
        ));
        for other in [
            NetworkId::derive(&newer, "5c06", None, None),
            NetworkId::derive(&consensus, "5c07", None, None),
            NetworkId::unbound(),
            network,
        ] {
            assert!(!verify_block(
                &key.service_key(),
                &other,
                7,
                &body,
                &root,
                &own
            ));
        }
        assert!(!verifies(8, &body, &root));
        assert!(!verifies(u64::from(u32::MAX) - 1, &body, &root));
        assert!(!verifies(7, &body, &StateRoot([4; 32])));
        // A sigil dropped, swapped in or reordered.
        assert!(!verifies(7, &published(&[sigil(1)]), &root));
        assert!(!verifies(7, &published(&[sigil(1), sigil(3)]), &root));
        let mut reordered = body.clone();
        reordered.reverse();
        assert!(!verifies(7, &reordered, &root));
        assert!(!verify_block(
            &validator_key(6).service_key(),
            &network,
            7,
            &body,
            &root,
            &signature
        ));

        // The block body's digest, rebuilt byte by byte: its tag and the
        // sigils' anchor groups (both test sigils share the genesis anchor,
        // so one group of two), with no publisher and no response.
        let [a, b] = body[..] else {
            panic!("two sigils")
        };
        assert_eq!(a.anchor, b.anchor);
        let mut body_preimage = vec![tag::BLOCK_BODY.0];
        body_preimage.extend_from_slice(&a.anchor.to_le_bytes());
        body_preimage.push(2);
        for sigil in [a, b] {
            body_preimage.extend_from_slice(&sigil.pubkey.to_bytes());
            body_preimage.extend_from_slice(&sigil.msg.0);
            body_preimage.extend_from_slice(&sigil.nonce);
            body_preimage.extend_from_slice(&sigil.t);
        }
        assert_eq!(body_preimage.len(), 1 + 9 + 2 * 112);
        let body_digest = hash(crate::hash::Untagged, &[&body_preimage]);
        assert_eq!(block_body_digest(&body), body_digest);

        let mut preimage = vec![tag::BLOCK_MESSAGE.0];
        preimage.extend_from_slice(&[1; 32]);
        preimage.extend_from_slice(&7u64.to_le_bytes());
        preimage.extend_from_slice(&body_digest);
        preimage.extend_from_slice(&[2; 32]);
        assert_eq!(preimage.len(), 105);
        let message = block_digest(&network, 7, &body, &root);
        assert_eq!(message, hash(crate::hash::Untagged, &[&preimage]));
        // A root signature over the same key is not a block signature.
        let as_root = key.attest_for_testing(&network, root).unwrap().signature;
        assert!(!verify_block(
            &key.service_key(),
            &network,
            7,
            &body,
            &root,
            &as_root
        ));
        assert_eq!(
            hex::encode(message),
            "2ce1a1328dfc6e88eff00582744cd03c5b191c2186e78c40537475d998f1f761"
        );
    }

    #[test]
    fn attests_only_roots_the_ledger_has_had() {
        let key = validator_key(5);
        let mut ledger = Ledger::<Pruned>::new_for_testing(LedgerConfig::new(4));
        ledger.ingest_block(1, [bundle(&[sigil(1)])]);
        let earlier = ledger.root();
        ledger.ingest_block(2, [bundle(&[sigil(2)])]);
        let tip = ledger.root();

        let network = ledger.network();
        for root in [StateRoot::genesis(), earlier, tip] {
            let signed = key.attest(&ledger, &root).expect("a root in the history");
            assert_eq!(
                signed
                    .attested(&key.service_key(), &network)
                    .map(|a| a.root()),
                Some(root)
            );
        }
        assert!(matches!(
            key.attest(&ledger, &StateRoot([0xab; 32])),
            Err(RootError::Unknown)
        ));

        let signed = key.attest(&ledger, &earlier).unwrap();
        assert!(
            signed
                .attested(&validator_key(6).service_key(), &network)
                .is_none()
        );
        let forged = SignedRoot {
            root: tip,
            ..signed
        };
        assert!(forged.attested(&key.service_key(), &network).is_none());
    }

    /// The root message is protocol format, so it is pinned, and it is the
    /// tagged hash of the network identity and the root, not the bare root.
    #[test]
    fn the_root_message_is_tagged_binds_the_network_and_is_pinned() {
        let network = NetworkId([1; 32]);
        let root = StateRoot([2; 32]);
        let message = root_digest(&network, &root);
        let mut preimage = vec![tag::ROOT_MESSAGE.0];
        preimage.extend_from_slice(&[1; 32]);
        preimage.extend_from_slice(&[2; 32]);
        assert_eq!(message, hash(crate::hash::Untagged, &[&preimage]));
        assert_ne!(message, root.digest());
        assert_eq!(
            hex::encode(message),
            "cc02a34e93458b8ae7d50d4a9087e15648e39deb061a269e4096126fbb8bfeec"
        );
    }

    /// Two histories of one network that part at a leaf count: the key
    /// attests the first's root there, again with the same bytes, and
    /// refuses the second at every count, while the first's next root
    /// stays signable.
    #[test]
    fn a_root_signs_once_at_its_count() {
        use crate::testing::sigil_anchored;
        let key = validator_key(5);
        let config = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let mut first = Ledger::<Pruned>::new_for_testing(config);
        let mut second = Ledger::<Pruned>::new_for_testing(config);
        assert_eq!(first.network(), second.network());
        let genesis = first.root();
        assert_eq!(
            first
                .ingest_block(1, [bundle(&[sigil_anchored(1, first.tip())])])
                .accepted,
            1
        );
        assert_eq!(
            second
                .ingest_block(1, [bundle(&[sigil_anchored(2, second.tip())])])
                .accepted,
            1
        );
        assert_ne!(first.root(), second.root());
        assert_eq!(first.history_leaf_count(), second.history_leaf_count());

        let signed = key.attest(&first, &first.root()).unwrap();
        assert_eq!(key.attest(&first, &first.root()).unwrap(), signed);
        assert!(matches!(
            key.attest(&second, &second.root()),
            Err(RootError::Forked)
        ));
        assert!(matches!(
            key.attest(&second, &genesis),
            Err(RootError::Forked)
        ));
        assert!(key.attest(&first, &genesis).is_ok());
        assert_eq!(
            first
                .ingest_block(2, [bundle(&[sigil_anchored(3, first.tip())])])
                .accepted,
            1
        );
        assert!(key.attest(&first, &first.root()).is_ok());
    }

    /// A key that signed a root at one count refuses a history that parts
    /// before it at every count, the later counts it never signed
    /// included, and still after a restart over the same stores. On its own
    /// history it signs earlier roots and later ones, and a later one moves
    /// the checkpoint.
    #[test]
    fn a_forked_ledger_gets_no_root_at_any_count() {
        use crate::testing::{
            MemoryCheckpoints, MemoryLeafStore, sigil_anchored, validator_key_with,
        };
        let config = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let grow = |ledger: &mut Ledger<Pruned>, from: u32, to: u32, seed: u8| {
            for h in from..to {
                let sigil = sigil_anchored(u128::from(seed) + u128::from(h), ledger.tip());
                assert_eq!(ledger.ingest_block(h, [bundle(&[sigil])]).accepted, 1);
            }
        };
        let mut first = Ledger::<Pruned>::new_for_testing(config);
        let mut second = Ledger::<Pruned>::new_for_testing(config);
        grow(&mut first, 1, 3, 10);
        grow(&mut second, 1, 3, 10);
        assert_eq!(first.root(), second.root());
        let common = first.root();
        grow(&mut first, 3, 5, 40);
        grow(&mut second, 3, 8, 80);

        let duties = Duties::of(crate::testing::TEST_SERVICE_LEAVES).unwrap();
        let checkpoints = MemoryCheckpoints::default();
        let key = |roots| {
            validator_key_with(
                7,
                DutyStores {
                    roots,
                    blocks: Box::new(MemoryLeafStore::at(duties.blocks.start)),
                    receipts: Box::new(MemoryLeafStore::at(duties.receipts.start)),
                    checkpoints: Box::new(checkpoints.clone()),
                },
            )
        };
        let signer = key(Box::new(MemoryLeafStore::at(duties.roots.start)));
        signer.attest(&first, &first.root()).unwrap();
        let held = checkpoints.get(&first.network()).unwrap();
        assert_eq!(held.n, first.history_leaf_count());

        for n in 1..=second.history_leaf_count() {
            let root = StateRoot::of(&second.ledger_ref_at(n).unwrap());
            assert!(
                matches!(signer.attest(&second, &root), Err(RootError::Forked)),
                "count {n}"
            );
        }
        signer.attest(&first, &common).unwrap();
        assert_eq!(checkpoints.get(&first.network()), Some(held));

        drop(signer);
        let restarted = key(Box::new(MemoryLeafStore::at(duties.roots.start + 8)));
        assert!(matches!(
            restarted.attest(&second, &second.root()),
            Err(RootError::Forked)
        ));
        grow(&mut first, 5, 6, 60);
        restarted.attest(&first, &first.root()).unwrap();
        let held = checkpoints.get(&first.network()).unwrap();
        assert_eq!(held.n, first.history_leaf_count());

        // A ledger short of the checkpoint is behind, not forked, and is
        // signed for once it reaches the checkpoint on the same history.
        let mut third = Ledger::<Pruned>::new_for_testing(config);
        grow(&mut third, 1, 3, 10);
        assert!(matches!(
            restarted.attest(&third, &common),
            Err(RootError::Behind)
        ));
        grow(&mut third, 3, 5, 40);
        grow(&mut third, 5, 6, 60);
        assert_eq!(third.root(), first.root());
        restarted.attest(&third, &common).unwrap();

        // An exhausted signer refuses before the checkpoint moves.
        drop(restarted);
        let exhausted = key(Box::new(MemoryLeafStore::at(duties.roots.end)));
        grow(&mut first, 6, 7, 70);
        assert!(matches!(
            exhausted.attest(&first, &first.root()),
            Err(RootError::Sign(SignError::Exhausted))
        ));
        assert_eq!(checkpoints.get(&first.network()), Some(held));
    }

    /// The same validator key signs on two networks that differ by DA
    /// marker. Their roots and root signatures are bound to each identity.
    #[test]
    fn a_root_signed_for_another_history_is_not_attested() {
        let key = validator_key(5);
        let config = |marker| LedgerConfig {
            marker,
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let mut dead = Ledger::<Pruned>::new_for_testing(config("5c05"));
        let mut live = Ledger::<Pruned>::new_for_testing(config("5c06"));
        assert_ne!(dead.network(), live.network());
        assert_ne!(dead.root(), live.root(), "each history has its own genesis");
        assert_eq!(dead.root(), StateRoot::genesis_of(&dead.network()));
        assert_eq!(live.root(), StateRoot::genesis_of(&live.network()));

        // A genesis-anchored sigil is anchored on one history only.
        let on_dead = crate::testing::sigil_anchored(1, dead.tip());
        let on_live = crate::testing::sigil_anchored(1, live.tip());
        assert_eq!(on_dead.anchor, on_live.anchor, "both at the genesis count");
        assert_eq!(live.ingest_block(1, [bundle(&[on_dead])]).accepted, 0);
        assert_eq!(dead.ingest_block(1, [bundle(&[on_dead])]).accepted, 1);
        assert_eq!(live.ingest_block(1, [bundle(&[on_live])]).accepted, 1);
        assert_ne!(dead.root(), live.root());

        for root in [StateRoot::genesis_of(&dead.network()), dead.root()] {
            let signed = key
                .attest(&dead, &root)
                .expect("a root of the dead history");
            assert!(
                signed
                    .attested(&key.service_key(), &dead.network())
                    .is_some()
            );
            assert!(
                signed
                    .attested(&key.service_key(), &live.network())
                    .is_none(),
                "the dead history's signature verifies on the live network"
            );
            assert!(key.attest(&live, &root).is_err());
        }
        // The signature binds the identity itself: were one root in both
        // histories, its signature for one would still not serve the other.
        let shared = StateRoot([7; 32]);
        let signed = key.attest_for_testing(&dead.network(), shared).unwrap();
        assert!(signed.verify(&dead.network()));
        assert!(!signed.verify(&live.network()));
        assert!(!signed.verify(&NetworkId::unbound()));
    }

    /// Each input to the ledger's network identity changes its genesis
    /// root. The unbound test identity has its own genesis root.
    #[test]
    fn a_ledgers_genesis_root_follows_its_network_identity() {
        use crate::parameters::Consensus;
        let base = LedgerConfig {
            marker: "5c05",
            unbound_for_testing: false,
            ..LedgerConfig::new(4)
        };
        let genesis = |config: LedgerConfig| Ledger::<Pruned>::new_for_testing(config).root();
        let unbound = LedgerConfig {
            unbound_for_testing: true,
            ..base
        };
        // These ledgers differ only in which validator signs their blocks.
        let first = LedgerConfig {
            consensus: base
                .consensus
                .with_sequencing(crate::parameters::Sequencing::Validator),
            validator: Some(validator_key(5).service_key()),
            ..base
        };
        let second = LedgerConfig {
            validator: Some(validator_key(6).service_key()),
            ..first
        };
        let variants = [
            base,
            LedgerConfig { marker: "", ..base },
            LedgerConfig {
                marker: "5c06",
                ..base
            },
            LedgerConfig {
                consensus: Consensus::new(2, 4),
                ..base
            },
            LedgerConfig {
                consensus: base
                    .consensus
                    .with_sequencing(crate::parameters::Sequencing::Validator),
                ..base
            },
            unbound,
            LedgerConfig {
                publisher: Some(crate::testing::publisher_key(7).public()),
                ..base
            },
            LedgerConfig {
                publisher: Some(crate::testing::publisher_key(8).public()),
                ..base
            },
            first,
            second,
        ];
        for (i, config) in variants.iter().enumerate() {
            assert_eq!(genesis(*config), StateRoot::genesis_of(&config.network()));
            for other in &variants[..i] {
                assert_ne!(genesis(*config), genesis(*other), "variant {i}");
            }
        }
        assert_eq!(unbound.network(), NetworkId::unbound());
        // Under L1 sequencing the validator pinned is not part of it.
        let l1_pinned = LedgerConfig {
            validator: Some(validator_key(5).service_key()),
            ..base
        };
        assert_eq!(l1_pinned.network(), base.network());
        let key = validator_key(5);
        let ledger = Ledger::<Pruned>::new_for_testing(first);
        let signed = key.attest(&ledger, &ledger.root()).unwrap();
        assert!(
            signed
                .attested(&key.service_key(), &first.network())
                .is_some()
        );
        assert!(
            signed
                .attested(&key.service_key(), &second.network())
                .is_none()
        );
        assert!(
            signed
                .attested(&key.service_key(), &base.network())
                .is_none()
        );
        assert_eq!(genesis(unbound), StateRoot::genesis());
        // Unbound fixtures share a genesis root across consensus settings.
        assert_eq!(genesis(LedgerConfig::new(9)), StateRoot::genesis());
    }

    /// Rotating the validator key, both sides of the rule. Under L1
    /// sequencing the validator orders nothing, so a new key leaves the
    /// network identity and its genesis root as they were: the rotation is
    /// a trust update, and a verifier still pinned to the old key refuses a
    /// root the new key attests (and the reverse) until it is updated.
    /// Under validator sequencing the validator is the sequencer and the
    /// publisher, so the same change is a new network, on which the old
    /// key's attestations count for nothing.
    #[test]
    fn rotating_the_validator_key_is_a_trust_update_under_l1_and_a_new_network_under_validator_sequencing()
     {
        use crate::parameters::Sequencing;
        let (old, new) = (validator_key(5), validator_key(6));
        let l1 = |key: &ValidatorKey| LedgerConfig {
            marker: "5c07",
            unbound_for_testing: false,
            publisher: Some(crate::testing::test_publisher().public()),
            validator: Some(key.service_key()),
            ..LedgerConfig::new(4)
        };
        assert_eq!(l1(&old).network(), l1(&new).network());
        let before = Ledger::<Pruned>::new_for_testing(l1(&old));
        let after = Ledger::<Pruned>::new_for_testing(l1(&new));
        assert_eq!(before.root(), after.root(), "the genesis root is kept");
        let network = after.network();
        let by_new = new.attest(&after, &after.root()).unwrap();
        assert!(by_new.attested(&new.service_key(), &network).is_some());
        assert!(
            by_new.attested(&old.service_key(), &network).is_none(),
            "a verifier pinned to the old key took the new key's root"
        );
        let by_old = old.attest(&before, &before.root()).unwrap();
        assert!(by_old.attested(&new.service_key(), &network).is_none());

        let l2 = |key: &ValidatorKey| LedgerConfig {
            consensus: l1(key).consensus.with_sequencing(Sequencing::Validator),
            publisher: None,
            ..l1(key)
        };
        assert_ne!(l2(&old).network(), l2(&new).network());
        let before = Ledger::<Pruned>::new_for_testing(l2(&old));
        let after = Ledger::<Pruned>::new_for_testing(l2(&new));
        assert_ne!(before.root(), after.root(), "a new genesis root");
        let by_old = old.attest(&before, &before.root()).unwrap();
        assert!(
            by_old
                .attested(&old.service_key(), &after.network())
                .is_none()
        );
        // The validator is the publisher there: the configured L1
        // publisher key plays no part.
        assert_eq!(
            LedgerConfig {
                publisher: Some(crate::testing::test_publisher().public()),
                ..l2(&old)
            }
            .network(),
            l2(&old).network()
        );
        assert_eq!(
            l2(&old).pinned_publisher(),
            Some(crate::claim::sigil::PublisherId(
                old.service_key().service_id()
            ))
        );
    }
}
