//! An in-memory [`NullifierDa`] backend.
//!
//! Every [`publish`](NullifierDa::publish) records the payload as one "block"
//! (indexed by publication order, used as its height) and its
//! [`scanner`](NullifierDa::scanner) replays those blocks in order, awaiting
//! new ones as they arrive. It lets the wallet → publisher → scan → validator
//! loop run entirely in-process, with no Bitcoin backend or funded wallet —
//! the default for the `publisher` binary and for tests.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{Handle, NullifierDa, NullifierScanner};

/// Interval the scanner waits before re-checking for a newly published block.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// A cloneable handle to a shared in-memory publication log.
#[derive(Debug, Clone, Default)]
pub struct MemoryDa {
    /// One entry per publication, in order; the index doubles as the height.
    blocks: Arc<Mutex<Vec<Vec<u8>>>>,
}

/// Handle to an in-memory publication: its block index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryHandle(pub usize);

impl Handle for MemoryHandle {}

/// A scanned in-memory block: one publication's payload at its height.
#[derive(Debug, Clone)]
pub struct MemoryBlock {
    /// The block height (publication index).
    pub height: u32,
    /// The publication payloads carried by this block.
    pub payloads: Vec<Vec<u8>>,
}

/// Pull-based scanner over a [`MemoryDa`]'s publication log.
#[derive(Debug)]
pub struct MemoryScanner {
    blocks: Arc<Mutex<Vec<Vec<u8>>>>,
    next: u32,
}

impl NullifierScanner for MemoryScanner {
    type Error = Infallible;
    type Block = MemoryBlock;

    async fn next_block(&mut self) -> Result<MemoryBlock, Infallible> {
        loop {
            {
                let blocks = self.blocks.lock().unwrap();
                if let Some(payload) = blocks.get(self.next as usize) {
                    let block = MemoryBlock {
                        height: self.next,
                        payloads: vec![payload.clone()],
                    };
                    self.next += 1;
                    return Ok(block);
                }
            }
            // Guard dropped above so publishers can append while we wait.
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }
}

impl NullifierDa for MemoryDa {
    type Handle = MemoryHandle;
    type Error = Infallible;
    type Scanner = MemoryScanner;

    async fn publish(&self, data: &[u8]) -> Result<MemoryHandle, Infallible> {
        let mut blocks = self.blocks.lock().unwrap();
        blocks.push(data.to_vec());
        Ok(MemoryHandle(blocks.len() - 1))
    }

    fn scanner(&self, from_height: u32) -> MemoryScanner {
        MemoryScanner {
            blocks: self.blocks.clone(),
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
        assert_eq!(da.publish(b"a").await.unwrap(), MemoryHandle(0));
        assert_eq!(da.publish(b"b").await.unwrap(), MemoryHandle(1));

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
            writer.publish(b"late").await.unwrap();
        });
        let block = scanner.next_block().await.unwrap();
        assert_eq!(block.payloads, vec![b"late".to_vec()]);
    }
}
