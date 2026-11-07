//! Where scanned publications sit on the DA layer: the transaction that
//! carried each sigil, and the block each ledger root came out of. Wallets
//! link their transfers to a block explorer through it.
//!
//! The scan loop records one [`PublishedBlock`] per ledger root a scanned
//! block carries accepted sigils of; the index is persisted as JSON lines
//! under the node's data dir and reloaded on start. The memory DA has no
//! transactions, so a node running on it leaves the index empty and every
//! lookup answers `404`.
//!
//! Routes (merged into the vRPC and archive routers, JSON):
//! - `GET /publication/{nullifier}` — `{ txid, height, block_hash }` of the
//!   transaction carrying the sigil with that nullifier.
//! - `GET /publications/{root}` — `{ height, block_hash, txids }` of the
//!   block whose commit produced the ledger root `root`: one transaction per
//!   bundle accepted there.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use serde::{Deserialize, Serialize};

use crate::rpc::parse_nullifier;
use glass_core::claim::sigil::{Sigil, decode_bundle};
use glass_core::ledger::StateRoot;
use glass_core::ledger::batch::Batch;
use glass_core::ledger::sigil_log::SigilRecord;
use glass_core::resource::id::PublicKey;

/// Basename of the JSON-lines file the index persists to.
pub const INDEX_FILE: &str = "publications.jsonl";

/// One DA block's publications, keyed by the transaction that carried each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedBlock {
    pub height: u32,
    /// The block hash, display hex.
    pub block_hash: String,
    /// The ledger root after this block, hex.
    pub root: String,
    pub txs: Vec<PublishedTx>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedTx {
    /// The transaction id, display hex.
    pub txid: String,
    /// The nullifiers of the sigils in the transaction's bundle, hex.
    pub nullifiers: Vec<String>,
}

impl PublishedBlock {
    /// Index a scanned block: one entry per ledger root its bundles' sigils
    /// were accepted under (`accepted_root`) — this block's own root for
    /// sigils it accepted now, an older root for bundles a DA reorganisation
    /// re-landed here — so the lookups answer with the block that carries
    /// them now. Only sigils the ledger accepted are listed; a bundle that
    /// merely reuses a nullifier, or that the ledger rejected, is not.
    ///
    /// Only the pinned publisher's records match (`accepted_root`), but
    /// anyone can post a byte-identical copy of its bundle: a third party's
    /// replay moves the receipts to the replayer's transaction. That is
    /// accepted, since the bundle and its sigils are the ledger's own either
    /// way.
    pub fn scanned<'a>(
        height: u32,
        block_hash: [u8; 32],
        publications: impl IntoIterator<Item = (String, &'a [u8])>,
        accepted_root: impl Fn(&SigilRecord) -> Option<StateRoot>,
    ) -> Vec<Self> {
        let mut blocks: Vec<Self> = Vec::new();
        for (txid, payload) in publications {
            // A bundle under L1 sequencing; under validator sequencing a
            // batch, whose blocks' sigils the ledger accepted when the
            // validator sequenced them.
            let sigils: Vec<(Sigil, PublicKey)> =
                match decode_bundle(payload).filter(|bundle| bundle.verify()) {
                    Some(bundle) => bundle
                        .sigils
                        .into_iter()
                        .map(|sigil| (sigil, bundle.publisher))
                        .collect(),
                    None => match Batch::decode(payload) {
                        Some(batch) => batch
                            .blocks
                            .into_iter()
                            .flat_map(|block| {
                                let publisher = block.publisher;
                                block
                                    .sigils
                                    .into_iter()
                                    .map(move |sigil| (sigil, publisher))
                            })
                            .collect(),
                        None => continue,
                    },
                };
            for (sigil, publisher) in &sigils {
                let Some(root) = accepted_root(&SigilRecord::of(sigil, *publisher)) else {
                    continue;
                };
                let root = hex::encode(root.digest());
                let at = match blocks.iter().position(|block| block.root == root) {
                    Some(at) => at,
                    None => {
                        blocks.push(Self {
                            height,
                            block_hash: hex::encode(block_hash),
                            root,
                            txs: Vec::new(),
                        });
                        blocks.len() - 1
                    }
                };
                let txs = &mut blocks[at].txs;
                let tx = match txs.iter().position(|tx| tx.txid == txid) {
                    Some(tx) => tx,
                    None => {
                        txs.push(PublishedTx {
                            txid: txid.clone(),
                            nullifiers: Vec::new(),
                        });
                        txs.len() - 1
                    }
                };
                txs[tx].nullifiers.push(hex::encode(sigil.nullifier().0));
            }
        }
        blocks
    }
}

/// `GET /publication/{nullifier}`: the transaction carrying a sigil.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationLocation {
    pub txid: String,
    pub height: u32,
    pub block_hash: String,
    /// The block's place among the blocks [`recent`](PublicationIndex::recent)
    /// lists, 1 the oldest.
    pub number: usize,
}

/// `GET /publications/{root}`: the publications of the block a root came
/// out of, one transaction per bundle whose sigils it accepted: the latest
/// scanned transaction carrying that bundle — after a reorganisation the one
/// that re-landed or republished it, or a byte-identical copy posted later —
/// at the latest block one of them was scanned in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockPublications {
    pub height: u32,
    pub block_hash: String,
    pub txids: Vec<String>,
}

#[derive(Default)]
struct Inner {
    blocks: Vec<PublishedBlock>,
    /// Root hex → (block, tx) indices, one per bundle accepted under the
    /// root; the latest transaction carrying the bundle wins.
    by_root: HashMap<String, Vec<(usize, usize)>>,
    /// Nullifier hex → (block, tx) indices; the latest publication wins.
    by_nullifier: HashMap<String, (usize, usize)>,
    /// The blocks that hold a bundle landing there now, in order: block
    /// `landed[i]` is number `i + 1`. Kept as blocks are inserted, so a
    /// listing reads only its page.
    landed: Vec<usize>,
    file: Option<File>,
}

/// A shared, cloneable index handle.
#[derive(Clone, Default)]
pub struct PublicationIndex(Arc<Mutex<Inner>>);

impl std::fmt::Debug for PublicationIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationIndex").finish_non_exhaustive()
    }
}

impl PublicationIndex {
    /// An index persisted to `<dir>/publications.jsonl`, loading whatever
    /// the file already holds.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let path: PathBuf = dir.join(INDEX_FILE);
        std::fs::create_dir_all(dir)?;
        let mut inner = Inner::default();
        if let Ok(file) = File::open(&path) {
            for line in BufReader::new(file).lines() {
                let block = serde_json::from_str(&line?)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                inner.insert(block);
            }
        }
        inner.file = Some(OpenOptions::new().append(true).create(true).open(&path)?);
        Ok(Self(Arc::new(Mutex::new(inner))))
    }

    /// Record a committed block, appending it to the file when persisted.
    pub fn record(&self, block: PublishedBlock) -> io::Result<()> {
        let mut inner = self.0.lock().unwrap();
        if let Some(file) = &mut inner.file {
            let mut line = serde_json::to_string(&block)?;
            line.push('\n');
            file.write_all(line.as_bytes())?;
            file.flush()?;
        }
        inner.insert(block);
        Ok(())
    }

    /// The transaction carrying the sigil with this nullifier.
    pub fn publication(&self, nullifier: &[u8; 32]) -> Option<PublicationLocation> {
        let inner = self.0.lock().unwrap();
        let &(b, t) = inner.by_nullifier.get(&hex::encode(nullifier))?;
        let block = &inner.blocks[b];
        Some(PublicationLocation {
            txid: block.txs[t].txid.clone(),
            height: block.height,
            block_hash: block.block_hash.clone(),
            number: inner.landed.partition_point(|&landed| landed <= b),
        })
    }

    /// The publications of the block whose commit produced `root`.
    pub fn publications_at(&self, root: &StateRoot) -> Option<BlockPublications> {
        let inner = self.0.lock().unwrap();
        let at_root = inner.by_root.get(&hex::encode(root.digest()))?;
        let latest = &inner.blocks[at_root.iter().map(|&(b, _)| b).max()?];
        Some(BlockPublications {
            height: latest.height,
            block_hash: latest.block_hash.clone(),
            txids: at_root
                .iter()
                .map(|&(b, t)| inner.blocks[b].txs[t].txid.clone())
                .collect(),
        })
    }

    /// The recorded blocks, newest first: those numbered below `before`
    /// when given, at most `limit`. Paged by number, not height: a DA block
    /// can hold several, one per ledger root. A transaction is listed where
    /// its bundle lands now, so one whose sigils a later block carried again
    /// (a re-land or a copy) is left out, and so is a block left with none.
    pub fn recent(&self, before: Option<usize>, limit: usize) -> Vec<PublishedBlock> {
        self.recent_numbered(before, limit)
            .into_iter()
            .map(|(_, block)| block)
            .collect()
    }

    /// [`recent`](Self::recent), each block with its number among all the
    /// blocks it lists, 1 the oldest, counted under the same lock.
    pub fn recent_numbered(
        &self,
        before: Option<usize>,
        limit: usize,
    ) -> Vec<(usize, PublishedBlock)> {
        let inner = self.0.lock().unwrap();
        let end = before.map_or(inner.landed.len(), |before| {
            before.saturating_sub(1).min(inner.landed.len())
        });
        inner.landed[..end]
            .iter()
            .enumerate()
            .rev()
            .take(limit)
            .map(|(i, &b)| {
                let number = i + 1;
                let block = &inner.blocks[b];
                let txs = (0..block.txs.len())
                    .filter(|&t| inner.lands_at(b, t))
                    .map(|t| block.txs[t].clone())
                    .collect();
                (
                    number,
                    PublishedBlock {
                        txs,
                        ..block.clone()
                    },
                )
            })
            .collect()
    }

    /// How many blocks [`recent`](Self::recent) lists in all: the blocks
    /// that carry a bundle landing there now.
    pub fn landed_blocks(&self) -> usize {
        self.0.lock().unwrap().landed.len()
    }

    /// The JSON routes over this index, to merge into a service's router.
    pub fn router(&self) -> Router {
        Router::new()
            .route("/publication/{nullifier}", get(publication))
            .route("/publications/{root}", get(publications_at))
            .with_state(self.clone())
    }
}

impl Inner {
    /// Whether transaction `t` of block `b` is where its bundle lands now.
    fn lands_at(&self, b: usize, t: usize) -> bool {
        self.blocks[b].txs[t]
            .nullifiers
            .iter()
            .all(|n| self.by_nullifier.get(n) == Some(&(b, t)))
    }

    /// Whether block `b` holds a bundle that lands there now.
    fn lands(&self, b: usize) -> bool {
        (0..self.blocks[b].txs.len()).any(|t| self.lands_at(b, t))
    }

    fn insert(&mut self, block: PublishedBlock) {
        let b = self.blocks.len();
        self.blocks.push(block);
        let block = &self.blocks[b];
        let at_root = self.by_root.entry(block.root.clone()).or_default();
        // Earlier blocks a bundle here lands again, which may no longer hold
        // one that lands there.
        let mut relanded = Vec::new();
        for (t, tx) in block.txs.iter().enumerate() {
            // A bundle is identified by the nullifiers accepted from it under
            // this root: each is accepted once, and every copy of the bundle
            // lists the same ones. A re-land, a republish or a copy replaces
            // the bundle's transaction, while a different bundle is listed
            // beside it — so a wallet linking a root's single transaction
            // never gets one that lacks its sigil.
            let bundle = at_root
                .iter()
                .position(|&(b, t)| self.blocks[b].txs[t].nullifiers == tx.nullifiers);
            match bundle {
                Some(at) => at_root[at] = (b, t),
                None => at_root.push((b, t)),
            }
            for nullifier in &tx.nullifiers {
                if let Some((earlier, _)) = self.by_nullifier.insert(nullifier.clone(), (b, t))
                    && earlier < b
                {
                    relanded.push(earlier);
                }
            }
        }
        for earlier in relanded {
            if !self.lands(earlier)
                && let Ok(at) = self.landed.binary_search(&earlier)
            {
                self.landed.remove(at);
            }
        }
        if self.lands(b) {
            self.landed.push(b);
        }
    }
}

async fn publication(
    State(index): State<PublicationIndex>,
    UrlPath(nullifier): UrlPath<String>,
) -> impl IntoResponse {
    let nullifier = match parse_nullifier(&nullifier) {
        Ok(nullifier) => nullifier,
        Err(response) => return response,
    };
    match index.publication(&nullifier) {
        Some(location) => Json(location).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            "no publication carries this nullifier",
        )
            .into_response(),
    }
}

async fn publications_at(
    State(index): State<PublicationIndex>,
    UrlPath(root): UrlPath<String>,
) -> impl IntoResponse {
    let root = match parse_nullifier(&root) {
        Ok(root) => StateRoot(root),
        Err(response) => return response,
    };
    match index.publications_at(&root) {
        Some(block) => Json(block).into_response(),
        None => (StatusCode::NOT_FOUND, "no indexed block produced this root").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::testing::{bundle, sigil};

    /// A block whose one transaction carries a bundle of `sigil(height)`,
    /// accepted under `root`.
    fn block(height: u32, root: u8) -> PublishedBlock {
        let payload = bundle(&[sigil(height as u128)]);
        let mut indexed = PublishedBlock::scanned(
            height,
            [height as u8; 32],
            [(format!("{height:064x}"), payload.as_slice())],
            |_| Some(StateRoot([root; 32])),
        );
        indexed.pop().unwrap()
    }

    /// The explorer's listing: newest first, paged by number, and a
    /// bundle a later block carried again is listed only there.
    #[test]
    fn recent_lists_where_bundles_land_now() {
        let index = PublicationIndex::default();
        for height in 1..=3 {
            index.record(block(height, height as u8)).unwrap();
        }
        let heights =
            |blocks: Vec<PublishedBlock>| blocks.iter().map(|b| b.height).collect::<Vec<_>>();
        assert_eq!(heights(index.recent(None, 10)), vec![3, 2, 1]);
        assert_eq!(heights(index.recent(None, 2)), vec![3, 2]);
        assert_eq!(heights(index.recent(Some(3), 10)), vec![2, 1]);

        // Block 2's bundle re-landed at height 4: listed there, not at 2.
        let mut again = block(2, 2);
        again.height = 4;
        again.block_hash = hex::encode([4u8; 32]);
        index.record(again).unwrap();
        assert_eq!(heights(index.recent(None, 10)), vec![4, 3, 1]);
    }

    /// One DA block indexed under two roots (bundles re-landed after a
    /// reorganisation beside one accepted there) is two entries at one
    /// height: a page boundary between them skips neither.
    #[test]
    fn pages_split_blocks_at_one_height() {
        let index = PublicationIndex::default();
        index.record(block(1, 0xa1)).unwrap();
        let payload = [bundle(&[sigil(2)]), bundle(&[sigil(3)])];
        let siblings = PublishedBlock::scanned(
            2,
            [2u8; 32],
            [2, 3].map(|tx| (format!("{tx:064x}"), payload[tx - 2].as_slice())),
            |record| {
                Some(StateRoot(
                    [if record.nullifier == sigil(2).nullifier() {
                        0xa1
                    } else {
                        0xa2
                    }; 32],
                ))
            },
        );
        assert_eq!(siblings.len(), 2);
        for sibling in siblings {
            index.record(sibling).unwrap();
        }

        let numbered = index.recent_numbered(None, 1);
        assert_eq!(numbered.len(), 1);
        let (number, newest) = &numbered[0];
        assert_eq!((*number, newest.height), (3, 2));
        let rest = index.recent_numbered(Some(*number), 10);
        assert_eq!(
            rest.iter().map(|(n, b)| (*n, b.height)).collect::<Vec<_>>(),
            vec![(2, 2), (1, 1)]
        );
        assert_ne!(rest[0].1.root, newest.root);
    }

    #[test]
    fn indexes_nullifiers_and_roots() {
        let index = PublicationIndex::default();
        let first = block(1, 0xa1);
        index.record(first.clone()).unwrap();
        index.record(block(2, 0xa2)).unwrap();

        let nullifier = hex::decode(&first.txs[0].nullifiers[0]).unwrap();
        let location = index.publication(nullifier.as_slice().try_into().unwrap());
        assert_eq!(
            location,
            Some(PublicationLocation {
                txid: format!("{:064x}", 1),
                height: 1,
                block_hash: hex::encode([1u8; 32]),
                number: 1,
            })
        );
        assert_eq!(
            index.publications_at(&StateRoot([0xa2; 32])),
            Some(BlockPublications {
                height: 2,
                block_hash: hex::encode([2u8; 32]),
                txids: vec![format!("{:064x}", 2)],
            })
        );
        assert_eq!(index.publication(&[0u8; 32]), None);
        assert_eq!(index.publications_at(&StateRoot([0; 32])), None);
    }

    /// A root's bundles, re-landed one by one after a reorganisation, stay
    /// listed one transaction each.
    #[test]
    fn publications_at_a_root_merge_over_blocks() {
        let index = PublicationIndex::default();
        let mut carried = block(1, 0xa1);
        carried.txs.extend(block(2, 0xa1).txs);
        index.record(carried).unwrap();
        index.record(block(3, 0xa1)).unwrap();
        index.record(block(2, 0xa1)).unwrap();

        assert_eq!(
            index.publications_at(&StateRoot([0xa1; 32])),
            Some(BlockPublications {
                height: 2,
                block_hash: hex::encode([2u8; 32]),
                txids: [1, 2, 3].map(|tx| format!("{tx:064x}")).to_vec(),
            })
        );
    }

    /// A bundle republished in a new transaction, or copied, replaces its
    /// transaction under the root instead of being listed beside it.
    #[test]
    fn a_republished_bundle_replaces_its_transaction() {
        let index = PublicationIndex::default();
        index.record(block(1, 0xa1)).unwrap();
        let payload = bundle(&[sigil(1)]);
        let copies = PublishedBlock::scanned(
            5,
            [5u8; 32],
            [5, 6].map(|tx| (format!("{tx:064x}"), payload.as_slice())),
            |_| Some(StateRoot([0xa1; 32])),
        );
        for copy in copies {
            index.record(copy).unwrap();
        }

        assert_eq!(
            index.publications_at(&StateRoot([0xa1; 32])),
            Some(BlockPublications {
                height: 5,
                block_hash: hex::encode([5u8; 32]),
                txids: vec![format!("{:064x}", 6)],
            })
        );
        assert_eq!(
            index.publication(&sigil(1).nullifier().0).unwrap().txid,
            format!("{:064x}", 6)
        );
    }

    /// The numbering a listing reads is kept as blocks are recorded, a
    /// re-land renumbering the blocks after the one it empties, and a
    /// reload rebuilds it the same.
    #[test]
    fn numbering_follows_re_lands_and_survives_a_reload() {
        let dir = std::env::temp_dir().join(format!("numbering-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        for height in 1..=3 {
            index.record(block(height, height as u8)).unwrap();
        }
        let mut again = block(2, 2);
        again.height = 4;
        index.record(again).unwrap();
        index.record(block(5, 5)).unwrap();
        let numbered = |index: &PublicationIndex| {
            index
                .recent_numbered(None, 10)
                .into_iter()
                .map(|(number, block)| (number, block.height))
                .collect::<Vec<_>>()
        };
        let listed = vec![(4, 5), (3, 4), (2, 3), (1, 1)];
        assert_eq!(numbered(&index), listed);
        assert_eq!(index.landed_blocks(), 4);
        assert_eq!(
            index.publication(&sigil(2).nullifier().0).unwrap().number,
            3
        );
        drop(index);

        let reloaded = PublicationIndex::open(&dir).unwrap();
        assert_eq!(numbered(&reloaded), listed);
        assert_eq!(reloaded.landed_blocks(), 4);
        assert_eq!(
            reloaded
                .recent_numbered(Some(3), 1)
                .into_iter()
                .map(|(number, block)| (number, block.height))
                .collect::<Vec<_>>(),
            vec![(2, 3)]
        );
        assert_eq!(
            reloaded
                .publication(&sigil(5).nullifier().0)
                .unwrap()
                .number,
            4
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reloads_from_disk() {
        let dir = std::env::temp_dir().join(format!("publications-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let index = PublicationIndex::open(&dir).unwrap();
        index.record(block(1, 0xa1)).unwrap();
        index.record(block(2, 0xa2)).unwrap();
        drop(index);

        let reloaded = PublicationIndex::open(&dir).unwrap();
        assert_eq!(
            reloaded
                .publications_at(&StateRoot([0xa1; 32]))
                .unwrap()
                .height,
            1
        );
        assert_eq!(
            reloaded
                .publications_at(&StateRoot([0xa2; 32]))
                .unwrap()
                .height,
            2
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
