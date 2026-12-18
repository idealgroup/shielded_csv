//! Protocol-wide constants (`protocol.md`, "System parameters").
//!
//! A network's rules are its [`Consensus`]: the [`CONSENSUS_VERSION`]
//! plus its `A`, `B`, [`Sequencing`] mode and network nonce. Any change to a hash preimage, wire or persistence
//! format, ingest rule or relation bumps [`CONSENSUS_VERSION`]. One history
//! under those rules is named by its [`NetworkId`], which adds the DA marker
//! and the pinned publishing and sequencing keys.

use serde::{Deserialize, Serialize};

use crate::hash::{Digest, hash};
use crate::resource::id::{PublicKey, tag};

/// The maximum age, in Shielded CSV blocks, of a sigil's `anchor`: ingest
/// accepts an anchor only among the last `A` roots of its own history. The
/// default; each network configures its own.
pub const MAX_ANCHOR_AGE: u32 = 100;

/// The nullifier uniqueness window `B`, in nullifier-bearing blocks: block
/// `n` suppresses an exact repeat of a pair `(d, t)` accepted under its
/// nullifier in blocks `(n - B, n]`, and a nullifier with no entry in them
/// leaves the window. Identical on every node and wallet; a node's retention `B'`
/// is a separate, per-node bound. The default; each network configures its own.
pub const UNIQUENESS_WINDOW: u32 = 10000;

/// The depth of the ledger's history ([`crate::ledger::tree`]), one leaf a
/// nullifier-bearing block. A tree of depth `D` has `4^D` positions; every
/// depth below is a consensus or account limit. The sigil, pending and
/// finalisation trees, and a deposit tree, may fill all their positions;
/// the indexed trees hold fewer, and so does the history, by ingest alone
/// (`Ledger::room`): its openings and prefix proofs admit a full tree.
pub const LEDGER_DEPTH: usize = 16;
/// A block's sigil tree, which
/// [`MAX_BLOCK_SIGILS`](crate::ledger::batch::MAX_BLOCK_SIGILS) fits.
pub const SIGIL_DEPTH: usize = 8;
/// The window's gap tree.
pub const WINDOW_DEPTH: usize = 15;
/// An account's received-coins set.
pub const RECEIVED_DEPTH: usize = 12;
/// An account's pending tree: the coins sent since its last finalisation.
pub const PENDING_DEPTH: usize = 6;
/// An account's finalisations, one leaf a ratchet.
pub const FINALISATIONS_DEPTH: usize = 12;
/// The coins one Send appends to the pending tree, fillers making up the
/// rest (`docs/morps.md` §5).
pub const SEND_SLOTS: usize = 16;
/// The window tiles one Exclude step checks (`docs/morps.md` §5).
pub const EXCLUSION_TILES: usize = 3;
/// The entry slots one Disprove step folds
/// (`docs/shielded-csv-sigil-mac.md` §6.3).
pub const DISPROVE_ENTRIES: usize = 56;

/// The version of the consensus rules this build runs.
// Version 9 keeps deferred replay inside the configured scan origin.
// Versions 7 and 8 were already used by prepared-payment and withdrawal
// networks with the earlier replay rule and cannot identify this one.
// Version 6 preserves replay-chain identity and stable publication metadata.
// Version 5 removes cache-dependent candidate selection. Version 4 adds sequencing to the consensus wire identity and validator
// batches as an alternative ingest rule; version 3 introduced counted MMR roots.
// Version 10 adds prepared sigils and binds their anchors to exclusion endpoints.
// Version 11 adds withdrawal commitments, claims and bridge acknowledgements.
// Version 12 adds typed onchain/Lightning withdrawal openings and the
// Lightning invoice commitment domain. Existing onchain hashes are unchanged.
// Version 13 carries each validator-sequenced block in a batch as a signed
// bundle with its root, under a validator signature over the whole block.
// Version 14 tags every hashed byte string, binds the sigil count into a
// block's sigil root, and commits the network identity in the genesis leaf
// and in the validator's root and block signatures. It changes every hash,
// root and signature.
// Version 15 commits each address to its own key, a free witness of the
// receive relation: `H_addr(Q, H_bid(identity, blind))`.
// Version 16 authenticates compact sigil bundles by a BIP 458 aggregate and
// commits anchors and public nonces in inclusion leaves.
// Version 17 binds the configured uniqueness window in the proof statements
// and passes it through recursive verification.
// Version 18 hashes with SHA3-256 in the MORPS fresh-sponge format under one
// tag, the node merge included. It changes every hash, root and signature.
// Version 19 scopes signed payment requests and detached handoffs to the
// deployment. The consensus version also scopes the network's genesis.
// Version 20 makes an address the account binding alone, `H_bid(identity,
// blind)`: a coin pays it and the receive relation takes no key. `H_addr(Q,
// b)` only names the courier mailbox.
// Version 21 removes the finalised index from account commitments.
// Version 22 removes the Lightning withdrawal opening, its claim encoding and
// hash domain 0x12; on-chain withdrawal hashes are unchanged.
// Version 23 lays proven objects out as MORPS records (`docs/morps.md`)
// under side channel 0x14 and every other hash under 0x17, makes every tree
// 4-ary of fixed depth, names ledgers by `(root, count)` pairs, and proves an account by
// the two-proof design: Exclude moves the anchor, Prepare replaces the
// prepared sigil and coin proof, a Send appends 16 coins to a pending tree,
// and each ratchet appends one finalisation to the history tree. It
// changes every hash, root, proof and signature.
// Version 24 keys the window, the sigil log and every lookup by nullifier
// digest, and adds the genesis deposit: a configured coin in a deposit sigil
// that leads block 1, credited by ReceiveDeposit. A ledger with one has
// another block 1; one without keeps its roots. The network identity hashes
// the network's nonce.
// Version 25 names the network's proof system ([`ProofSystem`]) in the
// consensus and the network identity.
// Version 26 authenticates sigils by MAC (`docs/shielded-csv-sigil-mac.md`):
// a sigil carries its tag `t`, signed and on the wire; admission accepts every
// distinct pair `(d, t)` under a nullifier and suppresses an exact repeat in
// the window; each window gap leaf carries the head of its key's list; the
// account commitment splits into the core a sigil commits to and the excluded
// point; and the identity names the first key slot's MAC key commitment.
// Version 28 makes a published sigil's sigil-tree leaf `H_PUBL(auth ‖
// publisher ‖ head)` (kind 0x46), binding the head of its nullifier's list
// after its block and no part of its signature, and the deposit sigil's
// `H_SIGIL(d ‖ 0 ‖ 0)`.
// Version 29 states the relations as the MORPS circuit does: an append tree
// holds up to `4^D` leaves, so a Send may fill the pending tree's last
// position and a Ratchet the finalisations', and ReceiveDeposit requires an
// anchor holding a block; the circuit pins the deposit leaf's two other
// slots to zero, as the clear relation already did.
pub const CONSENSUS_VERSION: u32 = 29;

// The defaults are one network's parameters, so they pass `Consensus::check_bounds`.
const _: () = assert!(MAX_ANCHOR_AGE <= UNIQUENESS_WINDOW);

/// Who orders sigils into ledger (L2) blocks: a network's sequencing mode,
/// fixed per deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sequencing {
    /// The L1 block producers: a ledger block is the sigils accepted from
    /// one DA block's bundles, so ledger blocks come no faster than DA
    /// blocks. The publisher signs receipts.
    #[default]
    L1,
    /// The validator: it orders admitted sigils into ledger blocks at its
    /// own pace, signs each root at once, and posts the blocks to the DA
    /// layer afterwards in batches (`ledger::batch`). It signs receipts.
    Validator,
}

impl Sequencing {
    /// The name configuration files and `/status` use.
    pub const fn name(self) -> &'static str {
        match self {
            Sequencing::L1 => "l1",
            Sequencing::Validator => "validator",
        }
    }
}

impl std::str::FromStr for Sequencing {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "l1" => Ok(Sequencing::L1),
            "validator" => Ok(Sequencing::Validator),
            other => Err(format!(
                "sequencing must be \"l1\" or \"validator\", not \"{other}\""
            )),
        }
    }
}

impl std::fmt::Display for Sequencing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The consensus a node or wallet runs: the rules' version and the network's
/// `A`, `B`, sequencing mode and nonce. Two parties agree on which sigils the
/// ledger accepts, and so on every root, only if they run the same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consensus {
    pub version: u32,
    pub max_anchor_age: u32,
    pub uniqueness_window: u32,
    pub sequencing: Sequencing,
    /// The network's nonce, drawn at random for a new chain: two chains
    /// under the same rules, marker and keys still have distinct identities
    /// ([`NetworkId::derive`]), and so distinct genesis ledgers.
    pub nonce: Digest,
    /// The proof system every account proof of the network is made and
    /// decided by.
    pub proof_system: ProofSystem,
}

/// The proof system of a network's account proofs: Mock's stand-in proofs,
/// or MORPS's, under the family key of its key directory (`docs/morps.md`
/// §8). A party holding one decides no proof of the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProofSystem {
    /// The wire tag for the test prover.
    Mock,
    /// The family key of the network's MORPS directory.
    Morps(Digest),
}

impl Consensus {
    /// This build's version with the default `A` and `B`.
    pub const DEFAULT: Self = Self::new(MAX_ANCHOR_AGE, UNIQUENESS_WINDOW);

    /// This build's version with a network's `A` and `B`, under L1
    /// sequencing and the zero nonce. This template carries the test proof
    /// system. A production network sets its family key with
    /// [`Self::with_proof_system`].
    pub const fn new(max_anchor_age: u32, uniqueness_window: u32) -> Self {
        Self {
            version: CONSENSUS_VERSION,
            max_anchor_age,
            uniqueness_window,
            sequencing: Sequencing::L1,
            nonce: [0; 32],
            proof_system: ProofSystem::Mock,
        }
    }

    /// This consensus under `sequencing`.
    pub const fn with_sequencing(self, sequencing: Sequencing) -> Self {
        Self { sequencing, ..self }
    }

    /// This consensus under the network nonce `nonce`.
    pub const fn with_nonce(self, nonce: Digest) -> Self {
        Self { nonce, ..self }
    }

    /// This consensus under `proof_system`.
    pub const fn with_proof_system(self, proof_system: ProofSystem) -> Self {
        Self {
            proof_system,
            ..self
        }
    }

    /// Require `1 <= A <= B`.
    pub fn check_bounds(&self) -> Result<(), InvalidWindowBounds> {
        if 1 <= self.max_anchor_age && self.max_anchor_age <= self.uniqueness_window {
            Ok(())
        } else {
            Err(InvalidWindowBounds {
                max_anchor_age: self.max_anchor_age,
                uniqueness_window: self.uniqueness_window,
            })
        }
    }

    /// Require `other`, a peer's consensus, to be this one.
    pub fn same_as(&self, other: &Consensus) -> Result<(), Box<ConsensusMismatch>> {
        if self == other {
            Ok(())
        } else {
            Err(Box::new(ConsensusMismatch {
                ours: *self,
                theirs: *other,
            }))
        }
    }
}

impl std::fmt::Display for Consensus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "(version {}, A={}, B={}, {} sequencing, {} proofs)",
            self.version,
            self.max_anchor_age,
            self.uniqueness_window,
            self.sequencing,
            self.proof_system
        )
    }
}

impl std::fmt::Display for ProofSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mock => f.write_str("Mock"),
            Self::Morps(key) => write!(f, "MORPS {}", hex::encode(key)),
        }
    }
}

/// The identity of one network: one ledger history under one set of rules.
///
/// ```text
/// network = H(0x2c ‖ version_le32 ‖ A_le32 ‖ B_le32 ‖ sequencing
///                  ‖ len(marker)_le32 ‖ marker
///                  ‖ publisher ‖ sequencer ‖ nonce ‖ proof_system)
/// ```
///
/// with `sequencing` one byte, `0` for L1 and `1` for validator, the DA
/// marker as its configured UTF-8 string, and `publisher` the pinned
/// publisher: `0x01` and its 32 bytes, or the single byte `0x00` for a
/// ledger that pins none. Under L1 sequencing the publisher is the
/// configured publisher's x-only key; under validator sequencing the
/// publisher *is* the validator, so the slot holds the pinned validator's
/// service ID, `H(0x3b ‖ service_key[49])` (idealgroup/shielded_csv#318,
/// "Parameters"). `sequencer` is encoded the same way: under validator
/// sequencing the validator's service ID, and under L1 sequencing always
/// `0x00`. `nonce` is the consensus's 32-byte network
/// nonce ([`Consensus::nonce`]). `proof_system` is `0x00` for Mock, or
/// `0x01` and MORPS's 32-byte family key ([`ProofSystem`]). **Protocol
/// format.**
///
/// A ledger's genesis deposit
/// ([`LedgerConfig::genesis_deposit`](crate::ledger::LedgerConfig::genesis_deposit))
/// is deliberately not in it: the deposit pays an account bound to the
/// genesis ledger, which this identity fixes, so the identity cannot name
/// that account. Block 1 binds the deposit instead (`docs/consensus.md`).
///
/// The publisher is in it because the pinned key decides which bundles
/// count and which key the ledger leaves attribute sigils to: two
/// deployments alike in everything else but pinning different publishers
/// accept different bundles and so build different histories, which must
/// not share a genesis root or a validator's signatures. The sequencer is
/// in it for the same reason under validator sequencing, where a ledger
/// takes only the blocks its pinned validator signed: two ledgers pinning
/// different validators follow different histories, so changing the
/// validator key there makes a new network. Under L1 sequencing the
/// validator orders nothing; whose root signatures a wallet takes is
/// settled by the key it pins, so rotating that key is a trust update for
/// every wallet and leaves the network identity and its genesis root as
/// they were.
///
/// Two things bind it. The ledger's genesis leaf commits it
/// ([`genesis_leaf`](crate::ledger::genesis_leaf)), so every root of the
/// history, every account identity bound to one, and every proof under one
/// belong to this network alone. And a validator signs a root together with
/// it ([`crate::validator`]), so a signature made on one network verifies on
/// no other, including an abandoned history the same key once signed.
///
/// Deployments that share their consensus and pinned keys use distinct DA markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NetworkId(pub Digest);

/// The most bytes a DA marker can have, the length of a Bitcoin txid: no
/// txid starts with a longer one. It is configured as twice as many hex
/// digits.
pub const DA_MARKER_MAX_BYTES: usize = 32;

/// Require `marker`, a DA marker as configured, to be one a network can run
/// under: whole bytes of hex, in either case, at most
/// [`DA_MARKER_MAX_BYTES`] of them; the empty marker is none. A node and a
/// wallet both hash the marker as configured into the [`NetworkId`], so both
/// apply this one rule, whichever DA backend the node runs: a marker only
/// one of them took would give a network the other cannot join, and
/// correcting it afterwards makes another network.
pub fn check_da_marker(marker: &str) -> Result<(), InvalidDaMarker> {
    if marker.len().is_multiple_of(2)
        && marker.len() <= 2 * DA_MARKER_MAX_BYTES
        && marker.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Ok(())
    } else {
        Err(InvalidDaMarker)
    }
}

/// A configured DA marker that [`check_da_marker`] refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidDaMarker;

impl std::fmt::Display for InvalidDaMarker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "marker must be the network's DA txid marker: an even number of hex digits, at \
             most {}, or empty for none",
            2 * DA_MARKER_MAX_BYTES
        )
    }
}

impl std::error::Error for InvalidDaMarker {}

impl NetworkId {
    /// The identity of the network running `consensus` on the DA `marker`.
    /// Under L1 sequencing it accepts bundles from `publisher` (any key if
    /// `None`), and `validator` is not part of the identity and is ignored.
    /// Under validator sequencing it requires blocks to be signed by the
    /// pinned `validator` alone, which is also the publisher: both slots
    /// hold its key, and `publisher` is ignored (a caller holding one has
    /// checked it equals the validator).
    pub fn derive(
        consensus: &Consensus,
        marker: &str,
        publisher: Option<&PublicKey>,
        validator: Option<&crate::xmss::PublicKey>,
    ) -> Self {
        let validator = validator.map(crate::xmss::PublicKey::service_id);
        let (publisher, sequencer) = match consensus.sequencing {
            Sequencing::L1 => (publisher.map(|key| key.to_bytes()), None),
            Sequencing::Validator => (validator, validator),
        };
        let mut preimage = Vec::with_capacity(13 + 4 + marker.len() + 66 + 32 + 33);
        preimage.extend_from_slice(&consensus.version.to_le_bytes());
        preimage.extend_from_slice(&consensus.max_anchor_age.to_le_bytes());
        preimage.extend_from_slice(&consensus.uniqueness_window.to_le_bytes());
        preimage.push(match consensus.sequencing {
            Sequencing::L1 => 0,
            Sequencing::Validator => 1,
        });
        let length = u32::try_from(marker.len()).expect("a configured marker fits a u32");
        preimage.extend_from_slice(&length.to_le_bytes());
        preimage.extend_from_slice(marker.as_bytes());
        for slot in [publisher, sequencer] {
            match slot {
                Some(id) => {
                    preimage.push(1);
                    preimage.extend_from_slice(&id);
                }
                None => preimage.push(0),
            }
        }
        preimage.extend_from_slice(&consensus.nonce);
        match consensus.proof_system {
            ProofSystem::Mock => preimage.push(0),
            ProofSystem::Morps(key) => {
                preimage.push(1);
                preimage.extend_from_slice(&key);
            }
        }
        Self(hash(tag::NETWORK, &[&preimage]))
    }

    /// The identity of a ledger bound to no network, `H(0x2c)`: what tests
    /// and in-process fixtures run, whatever their consensus, so that one
    /// set of fixtures serves ledgers of every window. No derived identity
    /// equals it, since [`Self::derive`] hashes more than the tag. A node
    /// and a wallet always derive theirs.
    pub fn unbound() -> Self {
        static ID: std::sync::OnceLock<Digest> = std::sync::OnceLock::new();
        Self(*ID.get_or_init(|| hash(tag::NETWORK, &[])))
    }
}

impl std::fmt::Display for NetworkId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// A peer running another [`Consensus`] than ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsensusMismatch {
    pub ours: Consensus,
    pub theirs: Consensus,
}

impl std::fmt::Display for ConsensusMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "consensus {} but the peer runs {}",
            self.ours, self.theirs
        )
    }
}

impl std::error::Error for ConsensusMismatch {}

/// A configured maximum anchor age `A` and uniqueness window `B` outside
/// `1 <= A <= B`.
///
/// Lifetime uniqueness never depends on `A`, but two other rules need
/// `A <= B`. A bundle from block `n`, anchored at `a`, scanned again at `n'`
/// after a DA reorganisation is refused as a repeat while `n' - n < B` and as
/// stale once `n' - a > A`, which covers every `n'` only if `A <= B`. And a
/// sigil anchored at the root `t` its exclusion evidence ends at is ingested
/// while `n - t <= A` but ratchetable with that exclusion evidence only
/// while `n - t <= B`; a later landing may need fresher evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidWindowBounds {
    pub max_anchor_age: u32,
    pub uniqueness_window: u32,
}

impl std::fmt::Display for InvalidWindowBounds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "maximum anchor age {} and uniqueness window {} must satisfy 1 <= A <= B: with A \
             above B, a bundle scanned again after a DA reorganisation could be accepted \
             twice, and a sigil could land too late to ratchet with the exclusion evidence \
             its wallet stored",
            self.max_anchor_age, self.uniqueness_window
        )
    }
}

impl std::error::Error for InvalidWindowBounds {}

/// The largest amount, in satoshis, a balance or a coin may hold: every
/// amount the relations produce is range-checked against it, on top of
/// integer arithmetic that never wraps.
pub const MAX_MONEY: u64 = 21_000_000 * 100_000_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_da_marker_is_whole_bytes_of_hex_no_longer_than_a_txid() {
        for marker in ["", "5c05", "5C05", &"ab".repeat(DA_MARKER_MAX_BYTES)] {
            assert_eq!(check_da_marker(marker), Ok(()), "{marker:?}");
        }
        let too_long = "ab".repeat(DA_MARKER_MAX_BYTES + 1);
        for marker in ["5c0", "5c0g", "0x5c05", " 5c05", "5c05 ", &too_long] {
            assert_eq!(check_da_marker(marker), Err(InvalidDaMarker), "{marker:?}");
        }
    }

    #[test]
    fn the_max_anchor_age_may_reach_but_not_exceed_the_uniqueness_window() {
        assert_eq!(Consensus::new(200, 200).check_bounds(), Ok(()));
        assert_eq!(
            Consensus::new(201, 200).check_bounds(),
            Err(InvalidWindowBounds {
                max_anchor_age: 201,
                uniqueness_window: 200
            })
        );
        assert!(Consensus::new(0, 200).check_bounds().is_err());
        assert_eq!(Consensus::DEFAULT.check_bounds(), Ok(()));
    }

    #[test]
    fn a_consensus_is_the_same_only_in_version_a_b_and_sequencing() {
        let ours = Consensus::new(100, 200);
        assert_eq!(ours.same_as(&Consensus::new(100, 200)), Ok(()));
        let theirs = Consensus {
            version: CONSENSUS_VERSION + 1,
            ..ours
        };
        let mismatch = ours.same_as(&theirs).unwrap_err();
        assert_eq!(*mismatch, ConsensusMismatch { ours, theirs });
        assert_eq!(
            mismatch.to_string(),
            format!(
                "consensus (version {CONSENSUS_VERSION}, A=100, B=200, l1 sequencing, Mock proofs) but the \
                 peer runs (version {}, A=100, B=200, l1 sequencing, Mock proofs)",
                CONSENSUS_VERSION + 1
            )
        );
        assert!(ours.same_as(&Consensus::new(99, 200)).is_err());
        assert!(ours.same_as(&Consensus::new(100, 201)).is_err());
        assert!(
            ours.same_as(&ours.with_sequencing(Sequencing::Validator))
                .is_err()
        );
    }

    /// The network identity is protocol format, so it is pinned, and it
    /// moves with every parameter it names: the version, `A`, `B`, the
    /// sequencing mode, the DA marker, the pinned publisher, the nonce and
    /// the proof system.
    #[test]
    fn the_network_identity_binds_every_parameter_and_is_pinned() {
        let consensus = Consensus {
            version: 13,
            max_anchor_age: 100,
            uniqueness_window: 200,
            sequencing: Sequencing::L1,
            nonce: [3; 32],
            proof_system: ProofSystem::Mock,
        };
        let publisher = crate::testing::publisher_key(7).public();
        let id = NetworkId::derive(&consensus, "5c05", Some(&publisher), None);
        assert_eq!(
            id.to_string(),
            "287e6cbab75c0395ef1ddcbc6f5c74773d176994e69a8693eb4f137d5b3b9512"
        );
        let mut preimage = vec![tag::NETWORK.0];
        preimage.extend_from_slice(&13u32.to_le_bytes());
        preimage.extend_from_slice(&100u32.to_le_bytes());
        preimage.extend_from_slice(&200u32.to_le_bytes());
        preimage.push(0);
        preimage.extend_from_slice(&4u32.to_le_bytes());
        preimage.extend_from_slice(b"5c05");
        preimage.push(1);
        preimage.extend_from_slice(&publisher.to_bytes());
        // No sequencer under L1 sequencing, whatever validator is named.
        preimage.push(0);
        // The nonce, then Mock's one zero byte.
        let with_nonce = |preimage: &[u8]| [preimage, &[3; 32], &[0]].concat();
        assert_eq!(id.0, hash(crate::hash::Untagged, &[&with_nonce(&preimage)]));
        let validator = crate::testing::validator_key(5).service_key();
        let other_validator = crate::testing::validator_key(6).service_key();
        assert_eq!(
            NetworkId::derive(&consensus, "5c05", Some(&publisher), Some(&validator)),
            id
        );
        // Under validator sequencing the pinned validator is the sequencer
        // and the publisher both: its key fills both slots, whatever
        // publisher is named.
        let sequenced = consensus.with_sequencing(Sequencing::Validator);
        let l2 = |validator| NetworkId::derive(&sequenced, "5c05", Some(&publisher), validator);
        let mut l2_preimage = preimage[..preimage.len() - 34].to_vec();
        l2_preimage[13] = 1;
        l2_preimage.push(1);
        l2_preimage.extend_from_slice(&validator.service_id());
        l2_preimage.push(1);
        l2_preimage.extend_from_slice(&validator.service_id());
        assert_eq!(
            l2(Some(&validator)).0,
            hash(crate::hash::Untagged, &[&with_nonce(&l2_preimage)])
        );
        assert_eq!(
            NetworkId::derive(&sequenced, "5c05", None, Some(&validator)),
            l2(Some(&validator))
        );
        assert_ne!(l2(Some(&validator)), l2(Some(&other_validator)));
        assert_ne!(l2(Some(&validator)), l2(None));
        assert_ne!(l2(None), id);
        // A ledger that pins no publisher hashes one zero byte there.
        let unpinned = NetworkId::derive(&consensus, "5c05", None, None);
        let len = preimage.len() - 34;
        preimage.truncate(len);
        preimage.extend_from_slice(&[0, 0]);
        assert_eq!(
            unpinned.0,
            hash(crate::hash::Untagged, &[&with_nonce(&preimage)])
        );

        let others = [
            NetworkId::derive(
                &Consensus {
                    version: 14,
                    ..consensus
                },
                "5c05",
                Some(&publisher),
                None,
            ),
            NetworkId::derive(
                &Consensus {
                    max_anchor_age: 99,
                    ..consensus
                },
                "5c05",
                Some(&publisher),
                None,
            ),
            NetworkId::derive(
                &Consensus {
                    uniqueness_window: 201,
                    ..consensus
                },
                "5c05",
                Some(&publisher),
                None,
            ),
            NetworkId::derive(
                &consensus.with_sequencing(Sequencing::Validator),
                "5c05",
                Some(&publisher),
                None,
            ),
            NetworkId::derive(&consensus, "5c06", Some(&publisher), None),
            NetworkId::derive(&consensus, "", Some(&publisher), None),
            NetworkId::derive(&consensus, "5C05", Some(&publisher), None),
            NetworkId::derive(
                &consensus,
                "5c05",
                Some(&crate::testing::publisher_key(8).public()),
                None,
            ),
            NetworkId::derive(
                &consensus.with_nonce([4; 32]),
                "5c05",
                Some(&publisher),
                None,
            ),
            NetworkId::derive(
                &consensus.with_proof_system(ProofSystem::Morps([5; 32])),
                "5c05",
                Some(&publisher),
                None,
            ),
            NetworkId::derive(
                &consensus.with_proof_system(ProofSystem::Morps([6; 32])),
                "5c05",
                Some(&publisher),
                None,
            ),
            unpinned,
            NetworkId::unbound(),
        ];
        for (i, other) in others.iter().enumerate() {
            assert_ne!(*other, id, "variant {i}");
            assert!(!others[..i].contains(other), "variant {i} repeats");
        }
        assert_eq!(
            NetworkId::unbound().0,
            hash(crate::hash::Untagged, &[&[tag::NETWORK.0]])
        );
    }

    #[test]
    fn sequencing_names_round_trip() {
        for mode in [Sequencing::L1, Sequencing::Validator] {
            assert_eq!(mode.name().parse::<Sequencing>(), Ok(mode));
        }
        assert!("l2".parse::<Sequencing>().is_err());
        assert_eq!(Sequencing::default(), Sequencing::L1);
    }
}
