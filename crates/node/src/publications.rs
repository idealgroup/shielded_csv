//! Where scanned publications sit on the DA layer: the transaction that
//! carried each sigil, and the block each ledger root came out of. Wallets
//! link their transfers to a block explorer through it.
//!
//! The scan loop records one [`PublishedBlock`] per nullifier-bearing block
//! it commits; the index is persisted as JSON lines under the node's data
//! dir and reloaded on start. The memory DA has no transactions, so a node
//! running on it leaves the index empty and every lookup answers `404`.
//!
//! Routes (merged into the vRPC and archive routers, JSON):
//! - `GET /publication/{nullifier}` — `{ txid, height, block_hash }` of the
//!   transaction carrying the sigil with that nullifier.
//! - `GET /publications/{root}` — `{ height, block_hash, txids }` of the
//!   block whose commit produced the ledger root `root`.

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
use glass_core::claim::sigil::decode_bundle;
use glass_core::ledger::StateRoot;
use glass_core::ledger::sigil_log::SigilRecord;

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
    /// Index a scanned block from its publications' payloads: each is a
    /// bundle whose sigils' nullifiers the transaction is recorded under.
    /// Undecodable payloads are skipped, as ingest rejects them.
    pub fn new<'a>(
        height: u32,
        block_hash: [u8; 32],
        root: StateRoot,
        publications: impl IntoIterator<Item = (String, &'a [u8])>,
    ) -> Self {
        let txs = publications
            .into_iter()
            .filter_map(|(txid, payload)| {
                let bundle = decode_bundle(payload)?;
                Some(PublishedTx {
                    txid,
                    nullifiers: bundle
                        .sigils
                        .iter()
                        .map(|s| hex::encode(s.nullifier().0))
                        .collect(),
                })
            })
            .collect();
        Self {
            height,
            block_hash: hex::encode(block_hash),
            root: hex::encode(root.digest()),
            txs,
        }
    }
}

impl PublishedBlock {
    /// Index a block that accepted nothing but carries bundles the ledger
    /// already holds, re-landed by a DA reorganisation: one entry per ledger
    /// root the bundles' sigils were accepted under (`accepted_root`), so the
    /// lookups answer with the block that carries them now. Only sigils the
    /// ledger accepted are listed; a bundle that merely reuses a nullifier
    /// changes nothing. An entry lists just the transactions re-landed in
    /// this block; the index merges it into what the root already lists.
    ///
    /// Only the pinned publisher's records match (`accepted_root`), but
    /// anyone can post a byte-identical copy of its bundle: a third party's
    /// replay moves the per-nullifier receipt to the replayer's transaction.
    /// That is accepted, since the bundle and its sigils are the ledger's own
    /// either way.
    pub fn relanded<'a>(
        height: u32,
        block_hash: [u8; 32],
        publications: impl IntoIterator<Item = (String, &'a [u8])>,
        accepted_root: impl Fn(&SigilRecord) -> Option<StateRoot>,
    ) -> Vec<Self> {
        let mut blocks: Vec<Self> = Vec::new();
        for (txid, payload) in publications {
            let Some(bundle) = decode_bundle(payload).filter(|bundle| bundle.verify()) else {
                continue;
            };
            for sigil in &bundle.sigils {
                let Some(root) = accepted_root(&SigilRecord::of(sigil, bundle.publisher)) else {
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
}

/// `GET /publications/{root}`: the publications of the block a root came
/// out of. When a reorganisation re-lands the block's bundles in several
/// blocks, the transactions of all of them, at the latest block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockPublications {
    pub height: u32,
    pub block_hash: String,
    pub txids: Vec<String>,
}

#[derive(Default)]
struct Inner {
    blocks: Vec<PublishedBlock>,
    /// Root hex → its publications, merged over every block recorded under it.
    by_root: HashMap<String, BlockPublications>,
    /// Nullifier hex → (block, tx) indices; the latest publication wins.
    by_nullifier: HashMap<String, (usize, usize)>,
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
        })
    }

    /// The publications of the block whose commit produced `root`.
    pub fn publications_at(&self, root: &StateRoot) -> Option<BlockPublications> {
        let inner = self.0.lock().unwrap();
        inner.by_root.get(&hex::encode(root.digest())).cloned()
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
    fn insert(&mut self, block: PublishedBlock) {
        let b = self.blocks.len();
        // A reorganisation can re-land a root's bundles in separate blocks;
        // a wallet matching the root's single transaction must never see
        // fewer than the block carried.
        let at_root = self
            .by_root
            .entry(block.root.clone())
            .or_insert_with(|| BlockPublications {
                height: block.height,
                block_hash: block.block_hash.clone(),
                txids: Vec::new(),
            });
        at_root.height = block.height;
        at_root.block_hash = block.block_hash.clone();
        for tx in &block.txs {
            if !at_root.txids.contains(&tx.txid) {
                at_root.txids.push(tx.txid.clone());
            }
        }
        for (t, tx) in block.txs.iter().enumerate() {
            for nullifier in &tx.nullifiers {
                self.by_nullifier.insert(nullifier.clone(), (b, t));
            }
        }
        self.blocks.push(block);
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

    fn block(height: u32, root: u8) -> PublishedBlock {
        let payload = bundle(&[sigil(height as u128)]);
        PublishedBlock::new(
            height,
            [height as u8; 32],
            StateRoot([root; 32]),
            [(format!("{height:064x}"), payload.as_slice())],
        )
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

    /// A root's block, re-landed transaction by transaction after a
    /// reorganisation, keeps listing every transaction it carried.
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
