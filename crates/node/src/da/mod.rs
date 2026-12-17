//! Data-availability layer for published nullifiers.
//!
//! The [`NullifierDa`] trait abstracts over the underlying backend (Bitcoin
//! signet via Taproot annexes or commit-reveal witnesses, etc.).

pub mod annex;
pub mod envelope;
pub mod fees;
pub mod memory;
pub mod network;

use std::fmt::Debug;
use std::future::Future;

/// What a caller has established this round about the payloads it waits on,
/// for [`NullifierDa::bump_fees`]: which a backend may spend more on, and
/// which it should sign nothing new for. A payload in neither, as one beyond
/// the page of bundles a round looks at, is not spent on either.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeeScope {
    /// The payloads, each with the generation it is published for, that the
    /// caller's ledger can still accept something from: the only
    /// publications whose fee may be raised.
    pub live: Vec<(Vec<u8>, u64)>,
    /// The payloads it can accept nothing from, as an L1 bundle whose sigils
    /// have all expired.
    pub dead: Vec<Vec<u8>>,
}

use serde::{Serialize, de::DeserializeOwned};

/// Publish nullifier data on a backend and read it back.
pub trait NullifierDa {
    /// A handle to a publication on the underlying backend, used to locate the
    /// data again.
    /// Serialisable, so a publisher can keep it across restarts.
    type Handle: Clone + Debug + PartialEq + Serialize + DeserializeOwned;
    type Error: Debug;
    /// Pull-based block scanner this backend produces; see [`scanner`].
    ///
    /// [`scanner`]: NullifierDa::scanner
    type Scanner: NullifierScanner<Error = Self::Error>;

    /// Whether the best chain this backend reports can fall behind blocks it
    /// reported before and catch up again: a networked backend failing over to
    /// a lagging replica, or reindexing. On a backend that cannot, a chain
    /// ending below the blocks a node scanned is a different chain.
    const MAY_LAG: bool;

    /// Whether every block this backend's scanner returns carries its
    /// median time past ([`ScannedBlock::median_time`]): the evidence a
    /// bridge needs that the chain it scanned is not a replica stuck in the
    /// past ([`crate::publications::PublicationIndex::caught_up_by`]).
    /// `false` by default: an undated backend (the in-memory one) is taken
    /// as current once its scan has reached its tip.
    fn dates_blocks(&self) -> bool {
        false
    }

    /// The median time past of the block with `hash` (as
    /// [`ScannedBlock::hash`] gives it), read from its header alone: what a
    /// block indexed undated is dated by. `None` when the backend does not
    /// date its blocks or does not know that one. `None` by default.
    fn median_time_of(
        &self,
        hash: [u8; 32],
    ) -> impl Future<Output = Result<Option<u64>, Self::Error>> + Send {
        let _ = hash;
        async { Ok(None) }
    }

    /// Publish `data` and return a handle locating it.
    ///
    /// `generation` names the requested landing: the caller keeps it
    /// durably, gives it again for every retry of that landing, and gives a
    /// new one when the same bytes must land again. A backend that keeps
    /// what it published carries a retry on through what it sent for that
    /// generation, never through what it sent for an earlier one, and
    /// answers with the handle of a transaction still on its way rather
    /// than publishing the bytes again; see [`generation`](Self::generation).
    fn publish(
        &self,
        data: &[u8],
        generation: u64,
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send;

    /// Raise the fee of publications that have waited too long to confirm,
    /// or that its mempool refuses for their fee, where this backend does:
    /// one it raises is then carried by another
    /// transaction, and no longer [`known`](Self::known) by its old handle,
    /// so the caller's retry ([`publish`](Self::publish) of the same
    /// generation) answers with the new one. The payload is the same.
    /// Only the publications of `scope.live` get a new fee; a backend may
    /// also keep `scope.dead` until the next call and sign no new
    /// transaction for those payloads when they are published, sending only
    /// what it signed before, so a caller passes the current scope before
    /// each round of retries. Nothing by default.
    fn bump_fees(&self, scope: &FeeScope) -> impl Future<Output = ()> + Send {
        let _ = scope;
        async {}
    }

    /// The generation `handle`, as a scanned block names it (see
    /// [`ScannedBlock::publications`]), carrying `data`, was published for,
    /// if this backend still knows: a caller attributes a landing of an
    /// earlier generation to that one, not to a newer generation of the same
    /// bytes. A handle can name carriers of other bytes too, as a txid does
    /// across witnesses, so the answer is for `data`. `None` by default.
    fn generation(&self, handle: &str, data: &[u8]) -> Option<u64> {
        let _ = (handle, data);
        None
    }

    /// The caller has durably recorded which generation the carrier
    /// `handle` of `data` (as [`generation`](Self::generation) takes them)
    /// belongs to, as scanned at DA height `height`, and so no longer needs
    /// this backend to say.
    /// The word is for `data` alone: a handle can name carriers of other
    /// bytes, whose landing it says nothing of. A backend
    /// that keeps what it published may forget that publication from now
    /// on, once this carrier's landing is deep enough; until then a retry
    /// still finds it. Nothing by default.
    fn recorded(&self, handle: &str, data: &[u8], height: u32) {
        let _ = (handle, data, height);
    }

    /// The handle a scanned block's name for a carrier (see
    /// [`ScannedBlock::publications`]) stands for, where the two are the
    /// same thing: a caller can then ask about a carrier it learned of only
    /// by scanning it. `None` by default.
    fn handle_of(&self, scanned: &str) -> Option<Self::Handle> {
        let _ = scanned;
        None
    }

    /// The carriers, as `(handle, data, height)`, [`recorded`](Self::recorded)
    /// holds the word of, with the scan height it was given, so a caller can
    /// withdraw any whose scan no longer stands (see [`revoked`](Self::revoked)),
    /// and give again the height of any whose logged scan is at another.
    /// None by default.
    fn recorded_handles(&self) -> Vec<(String, Vec<u8>, u32)> {
        Vec::new()
    }

    /// A reorganisation dropped the caller's scan of `handle` carrying
    /// `data`, which it had [`recorded`](Self::recorded): the word no longer
    /// stands. Nothing by default.
    fn revoked(&self, handle: &str, data: &[u8]) {
        let _ = (handle, data);
    }

    /// The carriers, as `(handle, data)`, this backend holds that
    /// [`recorded`](Self::recorded) has not been told of, so a caller that
    /// has recorded one of their landings can say so again: as when the
    /// backend could not keep the last word, or the caller stopped before
    /// giving it. None by default.
    fn unrecorded(&self) -> Vec<(String, Vec<u8>)> {
        Vec::new()
    }

    /// Whether the backend still has the publication of `data` behind
    /// `handle`: confirmed on the best chain or pending. `false` once a
    /// reorganisation disconnected it and it did not return, if it was never
    /// relayed, or if what the handle names carries other bytes.
    fn known(
        &self,
        handle: &Self::Handle,
        data: &[u8],
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;

    /// Height of the best chain's tip; `None` while the chain has no block.
    fn tip_height(&self) -> impl Future<Output = Result<Option<u32>, Self::Error>> + Send;

    /// Hash of the block at `height` on the best chain; `None` above its tip.
    /// What a scanner compares its trail against to find a reorganisation's
    /// fork point.
    fn block_hash(
        &self,
        height: u32,
    ) -> impl Future<Output = Result<Option<[u8; 32]>, Self::Error>> + Send;

    /// Build a stateful, pull-based scanner that yields published blocks one at
    /// a time, starting from `from_height`. The caller owns the cursor and
    /// drives it by repeatedly calling [`NullifierScanner::next_block`].
    fn scanner(&self, from_height: u32) -> Self::Scanner;

    /// The DA height of a block `error`, from a scan, says this backend no
    /// longer has and never will again, as one a pruned node discarded: the
    /// scan stops there rather than ask again. None by default.
    fn pruned_height(error: &Self::Error) -> Option<u32> {
        let _ = error;
        None
    }
}

/// A shared reference to a backend is itself a backend (all methods take
/// `&self`), so a component that owns a `NullifierDa` (e.g. a publisher) can
/// share one instance with other users of the backend.
impl<D: NullifierDa + Sync> NullifierDa for &D {
    type Handle = D::Handle;
    type Error = D::Error;
    type Scanner = D::Scanner;

    const MAY_LAG: bool = D::MAY_LAG;

    fn dates_blocks(&self) -> bool {
        (**self).dates_blocks()
    }

    fn median_time_of(
        &self,
        hash: [u8; 32],
    ) -> impl Future<Output = Result<Option<u64>, Self::Error>> + Send {
        (**self).median_time_of(hash)
    }

    fn publish(
        &self,
        data: &[u8],
        generation: u64,
    ) -> impl Future<Output = Result<Self::Handle, Self::Error>> + Send {
        (**self).publish(data, generation)
    }

    fn generation(&self, handle: &str, data: &[u8]) -> Option<u64> {
        (**self).generation(handle, data)
    }

    fn bump_fees(&self, scope: &FeeScope) -> impl Future<Output = ()> + Send {
        (**self).bump_fees(scope)
    }

    fn revoked(&self, handle: &str, data: &[u8]) {
        (**self).revoked(handle, data)
    }

    fn handle_of(&self, scanned: &str) -> Option<Self::Handle> {
        (**self).handle_of(scanned)
    }

    fn recorded_handles(&self) -> Vec<(String, Vec<u8>, u32)> {
        (**self).recorded_handles()
    }

    fn recorded(&self, handle: &str, data: &[u8], height: u32) {
        (**self).recorded(handle, data, height)
    }

    fn unrecorded(&self) -> Vec<(String, Vec<u8>)> {
        (**self).unrecorded()
    }

    fn known(
        &self,
        handle: &Self::Handle,
        data: &[u8],
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        (**self).known(handle, data)
    }

    fn tip_height(&self) -> impl Future<Output = Result<Option<u32>, Self::Error>> + Send {
        (**self).tip_height()
    }

    fn block_hash(
        &self,
        height: u32,
    ) -> impl Future<Output = Result<Option<[u8; 32]>, Self::Error>> + Send {
        (**self).block_hash(height)
    }

    fn scanner(&self, from_height: u32) -> Self::Scanner {
        (**self).scanner(from_height)
    }

    fn pruned_height(error: &Self::Error) -> Option<u32> {
        D::pruned_height(error)
    }
}

/// A stateful, pull-based scanner over a backend's blocks, produced by
/// [`NullifierDa::scanner`]. Each [`next_block`](NullifierScanner::next_block)
/// call yields the next block, with or without publications, awaiting it if
/// it has not been produced yet, so a consumer can simply loop.
pub trait NullifierScanner {
    type Error: Debug;
    /// Per-block result yielded by [`next_block`](NullifierScanner::next_block).
    type Block: ScannedBlock;

    /// Return the block at the next height, waiting until it is available.
    /// The cursor advances only past successfully scanned blocks.
    fn next_block(&mut self) -> impl Future<Output = Result<Self::Block, Self::Error>> + Send;

    /// Return the block at the next height if it has been mined, `None`
    /// otherwise — without waiting, so a caller can check the chain between
    /// attempts without ever abandoning a block half-scanned.
    fn try_next_block(
        &mut self,
    ) -> impl Future<Output = Result<Option<Self::Block>, Self::Error>> + Send;
}

/// What a scan loop needs from a scanned block: where it sits, what it
/// extends, and the publications it carries.
pub trait ScannedBlock {
    fn height(&self) -> u32;
    fn hash(&self) -> [u8; 32];
    /// The parent's hash: a mismatch with the previously scanned block is a
    /// reorganisation.
    fn prev_hash(&self) -> [u8; 32];
    /// The publications, in block order, as (handle, payload).
    fn publications(&self) -> Vec<(String, Vec<u8>)>;
    /// The block's median time past (the median of its own and its ten
    /// predecessors' header times), in Unix seconds, as the backend reports
    /// it; `None` on a backend that does not date blocks
    /// ([`NullifierDa::dates_blocks`]). Unlike a header time it never
    /// decreases along a chain, and while miners' clocks are honest it is
    /// before the time a block was mined: so a chain whose block has a
    /// median time past at or after some time holds, up to that block,
    /// every block mined before that time.
    fn median_time(&self) -> Option<u64> {
        None
    }
}
