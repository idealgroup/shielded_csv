//! An in-memory [`NullifierDa`] backend.
//!
//! Every [`publish`](NullifierDa::publish) records the payload as one "block"
//! (indexed by publication order, used as its height) and its
//! [`scanner`](NullifierDa::scanner) replays those blocks in order, awaiting
//! new ones as they arrive. It lets the wallet → publisher → scan → validator
//! loop run entirely in-process, with no Bitcoin backend or funded wallet —
//! the default for the `node` binary and for tests.
//!
//! Blocks carry synthetic hashes chained to their parent, and tests can
//! [`reorg`](MemoryDa::reorg) the chain and [`mine`](MemoryDa::mine) any
//! blocks onto it, so reorganisation handling runs without Bitcoin too.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{NullifierDa, NullifierScanner, ScannedBlock};

/// Interval the scanner waits before re-checking for a newly published block.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A cloneable handle to a shared in-memory chain.
#[derive(Debug, Clone, Default)]
pub struct MemoryDa {
    chain: Arc<Mutex<Chain>>,
}

#[derive(Debug, Default)]
struct Chain {
    /// The best chain, oldest first; the index doubles as the height.
    blocks: Vec<MemoryBlock>,
    /// Blocks ever mined, so a block mined again after a reorg gets a new
    /// hash even with the same payloads.
    mined: u64,
    /// Whether this chain dates its blocks ([`MemoryDa::dated`]).
    dated: bool,
}

impl Chain {
    fn mine(&mut self, payloads: Vec<Vec<u8>>) -> u32 {
        self.mine_at(payloads, None)
    }

    fn mine_at(&mut self, payloads: Vec<Vec<u8>>, median_time: Option<u64>) -> u32 {
        let height = self.blocks.len() as u32;
        let prev_hash = self.blocks.last().map_or([0u8; 32], |block| block.hash);
        self.mined += 1;
        let mut preimage = prev_hash.to_vec();
        preimage.extend_from_slice(&self.mined.to_le_bytes());
        let hash = shielded_csv_core::hash::hash(shielded_csv_core::hash::Untagged, &[&preimage]);
        self.blocks.push(MemoryBlock {
            height,
            hash,
            prev_hash,
            payloads,
            median_time,
        });
        height
    }
}

/// Handle to an in-memory publication: the block it was mined in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryHandle {
    pub height: u32,
    pub hash: [u8; 32],
}

/// A scanned in-memory block.
#[derive(Debug, Clone)]
pub struct MemoryBlock {
    /// The block height (index in the chain).
    pub height: u32,
    /// The block's synthetic hash.
    pub hash: [u8; 32],
    /// Its parent's hash; all zero for the first block.
    pub prev_hash: [u8; 32],
    /// The publication payloads carried by this block.
    pub payloads: Vec<Vec<u8>>,
    /// The median time past it was mined with ([`MemoryDa::mine_at`]), if
    /// any.
    pub median_time: Option<u64>,
}

impl ScannedBlock for MemoryBlock {
    fn height(&self) -> u32 {
        self.height
    }

    fn hash(&self) -> [u8; 32] {
        self.hash
    }

    fn prev_hash(&self) -> [u8; 32] {
        self.prev_hash
    }

    fn publications(&self) -> Vec<(String, Vec<u8>)> {
        self.payloads
            .iter()
            .map(|payload| (self.height.to_string(), payload.clone()))
            .collect()
    }

    fn median_time(&self) -> Option<u64> {
        self.median_time
    }
}

impl MemoryDa {
    /// A chain that dates its blocks ([`NullifierDa::dates_blocks`]), as a
    /// Bitcoin backend does: each block carries the median time past it is
    /// mined with ([`Self::mine_at`]), and a block mined or published
    /// without one carries none.
    pub fn dated() -> Self {
        let da = Self::default();
        da.chain.lock().unwrap().dated = true;
        da
    }

    /// Mine a block carrying `payloads` with the median time past
    /// `median_time`, returning its height.
    pub fn mine_at(&self, payloads: Vec<Vec<u8>>, median_time: u64) -> u32 {
        self.chain
            .lock()
            .unwrap()
            .mine_at(payloads, Some(median_time))
    }

    /// Mine a block carrying `payloads` (possibly none) onto the best chain,
    /// returning its height.
    pub fn mine(&self, payloads: Vec<Vec<u8>>) -> u32 {
        self.chain.lock().unwrap().mine(payloads)
    }

    /// Disconnect every block above `fork`: the chain continues from there
    /// with whatever is mined or published next.
    pub fn reorg(&self, fork: u32) {
        self.chain
            .lock()
            .unwrap()
            .blocks
            .truncate(fork as usize + 1);
    }

    /// The payloads of the block at `height` on the best chain.
    pub fn payloads(&self, height: u32) -> Option<Vec<Vec<u8>>> {
        let chain = self.chain.lock().unwrap();
        Some(chain.blocks.get(height as usize)?.payloads.clone())
    }
}

/// Pull-based scanner over a [`MemoryDa`]'s chain.
#[derive(Debug)]
pub struct MemoryScanner {
    chain: Arc<Mutex<Chain>>,
    next: u32,
}

impl NullifierScanner for MemoryScanner {
    type Error = Infallible;
    type Block = MemoryBlock;

    async fn next_block(&mut self) -> Result<MemoryBlock, Infallible> {
        loop {
            if let Some(block) = self.try_next_block().await? {
                return Ok(block);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    async fn try_next_block(&mut self) -> Result<Option<MemoryBlock>, Infallible> {
        let chain = self.chain.lock().unwrap();
        let block = chain.blocks.get(self.next as usize).cloned();
        if block.is_some() {
            self.next += 1;
        }
        Ok(block)
    }
}

impl NullifierDa for MemoryDa {
    type Handle = MemoryHandle;
    type Error = Infallible;
    type Scanner = MemoryScanner;

    /// The chain lives in this process: one shorter than a node scanned is a
    /// different chain, such as a restarted DA behind a persisted data
    /// directory, which grows only when the node itself publishes.
    const MAY_LAG: bool = false;

    fn dates_blocks(&self) -> bool {
        self.chain.lock().unwrap().dated
    }

    /// Known for a block on the best chain only.
    async fn median_time_of(&self, hash: [u8; 32]) -> Result<Option<u64>, Infallible> {
        let chain = self.chain.lock().unwrap();
        Ok((chain.blocks.iter())
            .find(|block| block.hash == hash)
            .and_then(|block| block.median_time))
    }

    /// Mined at once, so a retry never finds the publication on its way:
    /// every call mines a block, whatever its `generation`.
    async fn publish(&self, data: &[u8], _generation: u64) -> Result<MemoryHandle, Infallible> {
        let mut chain = self.chain.lock().unwrap();
        let height = chain.mine(vec![data.to_vec()]);
        let hash = chain.blocks[height as usize].hash;
        Ok(MemoryHandle { height, hash })
    }

    /// Every publication is mined at once, so it is known exactly while its
    /// block is on the best chain.
    async fn known(&self, handle: &MemoryHandle, data: &[u8]) -> Result<bool, Infallible> {
        let chain = self.chain.lock().unwrap();
        Ok(chain
            .blocks
            .get(handle.height as usize)
            .is_some_and(|block| {
                block.hash == handle.hash && block.payloads.iter().any(|payload| payload == data)
            }))
    }

    async fn tip_height(&self) -> Result<Option<u32>, Infallible> {
        let chain = self.chain.lock().unwrap();
        Ok(chain.blocks.len().checked_sub(1).map(|tip| tip as u32))
    }

    async fn block_hash(&self, height: u32) -> Result<Option<[u8; 32]>, Infallible> {
        let chain = self.chain.lock().unwrap();
        Ok(chain.blocks.get(height as usize).map(|block| block.hash))
    }

    fn scanner(&self, from_height: u32) -> MemoryScanner {
        MemoryScanner {
            chain: self.chain.clone(),
            next: from_height,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_then_scan_in_order() {
        let da = MemoryDa::default();
        assert_eq!(da.publish(b"a", 0).await.unwrap().height, 0);
        assert_eq!(da.publish(b"b", 0).await.unwrap().height, 1);

        let mut scanner = da.scanner(0);
        let first = scanner.next_block().await.unwrap();
        assert_eq!((first.height, first.payloads), (0, vec![b"a".to_vec()]));
        let second = scanner.next_block().await.unwrap();
        assert_eq!((second.height, second.payloads), (1, vec![b"b".to_vec()]));
    }

    #[tokio::test]
    async fn scanner_awaits_a_later_publication() {
        let da = MemoryDa::default();
        let mut scanner = da.scanner(0);
        let writer = da.clone();
        tokio::spawn(async move {
            writer.publish(b"late", 0).await.unwrap();
        });
        let block = scanner.next_block().await.unwrap();
        assert_eq!(block.payloads, vec![b"late".to_vec()]);
    }
}
