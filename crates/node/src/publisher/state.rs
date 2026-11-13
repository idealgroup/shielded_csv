//! Publisher representation and signing ownership. Only the active mode owns
//! publication bodies; a durable validator has an index instead of memory maps.
use super::*;
use std::collections::BTreeMap;

pub(super) enum Mode<H> {
    L1 {
        directory: Option<PathBuf>,
        published: Vec<Published<H>>,
    },
    /// The with_ledger → sequencing_with builder transition has not finished.
    ValidatorSetup,
    Validator {
        key: ValidatorKey,
        storage: ValidatorStorage<H>,
    },
}

pub(super) enum ValidatorStorage<H> {
    Memory(MemoryHistory<H>),
    Disk {
        directory: PathBuf,
        index: index::Index,
    },
}

pub(super) struct MemoryHistory<H> {
    published: Vec<Published<H>>,
    signed: SignedHistory,
}

pub(super) struct SignedHistory {
    sequenced: BTreeMap<u64, (Arc<L2Block>, Option<usize>)>,
    unposted: Vec<Arc<L2Block>>,
    pub(super) bytes: usize,
    pub(super) limit: usize,
}

impl<H> Default for MemoryHistory<H> {
    fn default() -> Self {
        Self {
            published: Vec::new(),
            signed: SignedHistory::default(),
        }
    }
}

impl Default for SignedHistory {
    fn default() -> Self {
        Self {
            sequenced: BTreeMap::new(),
            unposted: Vec::new(),
            bytes: 0,
            limit: MAX_MEMORY_HISTORY_BYTES,
        }
    }
}

impl<H: Clone + PartialEq + Serialize + serde::de::DeserializeOwned> Mode<H> {
    pub(super) fn new(sequencing: Sequencing) -> Self {
        match sequencing {
            Sequencing::L1 => Self::L1 {
                directory: None,
                published: Vec::new(),
            },
            Sequencing::Validator => Self::ValidatorSetup,
        }
    }

    pub(super) fn sequencing(&self) -> Sequencing {
        match self {
            Self::L1 { .. } => Sequencing::L1,
            Self::ValidatorSetup | Self::Validator { .. } => Sequencing::Validator,
        }
    }

    pub(super) fn require_configured(&self) -> io::Result<()> {
        if matches!(self, Self::ValidatorSetup) {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "validator publisher requires its pinned signing key",
            ))
        } else {
            Ok(())
        }
    }

    pub(super) fn install_validator(&mut self, key: ValidatorKey) {
        match self {
            Self::ValidatorSetup => {
                *self = Self::Validator {
                    key,
                    storage: ValidatorStorage::Memory(MemoryHistory::default()),
                }
            }
            Self::Validator { key: held, .. } => *held = key,
            Self::L1 { .. } => panic!("only validator sequencing signs with the validator key"),
        }
    }

    pub(super) fn validator_key(&self) -> &ValidatorKey {
        match self {
            Self::Validator { key, .. } => key,
            _ => panic!("validator sequencing needs the validator key"),
        }
    }

    pub(super) fn receipt(&self, publisher: &PublisherKey, sigil: &Sigil) -> Signature {
        match self {
            Self::L1 { .. } => publisher.receipt(sigil),
            Self::Validator { key, .. } => key.receipt(sigil),
            Self::ValidatorSetup => panic!("configure the validator signing key before admission"),
        }
    }

    pub(super) fn receipt_pubkey(&self, publisher: &PublisherKey) -> PublicKey {
        match self {
            Self::L1 { .. } => publisher.public(),
            Self::Validator { key, .. } => PublicKey(key.public()),
            Self::ValidatorSetup => panic!("configure the validator signing key before admission"),
        }
    }

    pub(super) fn persist_validator(&mut self, directory: PathBuf, index: index::Index) {
        match self {
            Self::Validator { storage, .. } => {
                *storage = ValidatorStorage::Disk { directory, index }
            }
            _ => unreachable!("only a configured validator opens the index"),
        }
    }

    pub(super) fn persist_l1(&mut self, directory: PathBuf) {
        match self {
            Self::L1 {
                directory: held, ..
            } => *held = Some(directory),
            _ => unreachable!("only L1 replays its publication vector"),
        }
    }

    pub(super) fn directory(&self) -> Option<&Path> {
        match self {
            Self::L1 { directory, .. } => directory.as_deref(),
            Self::Validator {
                storage: ValidatorStorage::Disk { directory, .. },
                ..
            } => Some(directory),
            _ => None,
        }
    }

    pub(super) fn index(&self) -> Option<&index::Index> {
        match self {
            Self::Validator {
                storage: ValidatorStorage::Disk { index, .. },
                ..
            } => Some(index),
            _ => None,
        }
    }

    pub(super) fn memory(&self) -> Option<&SignedHistory> {
        match self {
            Self::Validator {
                storage: ValidatorStorage::Memory(history),
                ..
            } => Some(&history.signed),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn memory_mut(&mut self) -> Option<&mut SignedHistory> {
        match self {
            Self::Validator {
                storage: ValidatorStorage::Memory(history),
                ..
            } => Some(&mut history.signed),
            _ => None,
        }
    }

    pub(super) fn publications(&self) -> &[Published<H>] {
        match self {
            Self::L1 { published, .. } => published,
            Self::Validator {
                storage: ValidatorStorage::Memory(history),
                ..
            } => &history.published,
            _ => &[],
        }
    }

    pub(super) fn publications_mut(&mut self) -> &mut Vec<Published<H>> {
        match self {
            Self::L1 { published, .. } => published,
            Self::Validator {
                storage: ValidatorStorage::Memory(history),
                ..
            } => &mut history.published,
            _ => unreachable!("indexed history never uses publication vectors"),
        }
    }

    pub(super) fn history_full(&self, queued: usize, block_size: usize) -> bool {
        self.memory().is_some_and(|history| {
            history.bytes
                + queued * glass_core::claim::sigil::SIGIL_BYTES
                + queued.div_ceil(block_size) * glass_core::ledger::batch::BLOCK_OVERHEAD
                > history.limit
        })
    }

    pub(super) fn in_flight(&self) -> Option<&Published<H>> {
        self.publications().last().filter(|p| !p.ingested)
    }

    pub(super) fn carried(&self, handle: &H) -> Option<Vec<u8>> {
        match self.index() {
            Some(index) => index.carried(handle),
            None => self
                .publications()
                .iter()
                .rev()
                .find(|p| p.handles.contains(handle))
                .map(|p| p.payload.bytes()),
        }
    }

    pub(super) fn listing(&self, before: Option<u64>, limit: usize) -> Vec<SequencedBlock<H>> {
        if let Some(index) = self.index() {
            return index.listing(before, limit);
        }
        let Some(history) = self.memory() else {
            return Vec::new();
        };
        use std::ops::Bound::{Excluded, Unbounded};
        let mut page_bytes = 0;
        history
            .sequenced
            .range((Unbounded, before.map_or(Unbounded, Excluded)))
            .rev()
            .take(limit)
            .take_while(|(_, (block, _))| {
                let fits = page_bytes == 0 || page_bytes + block.encoded_len() <= MAX_BATCH_BYTES;
                page_bytes += block.encoded_len();
                fits
            })
            .map(|(_, (block, batch))| {
                let posting = match batch.map(|index| &self.publications()[index]) {
                    None => Posting::Sequenced,
                    Some(published) => match (
                        published.ingested && published.on_chain,
                        published.landed.last(),
                    ) {
                        (true, Some(&height)) => Posting::Landed {
                            handles: published.handles.clone(),
                            height,
                        },
                        _ => Posting::Posted {
                            handles: published.handles.clone(),
                        },
                    },
                };
                SequencedBlock {
                    block: block.as_ref().clone(),
                    posting,
                }
            })
            .collect()
    }

    pub(super) fn count(&self) -> u64 {
        match self.index() {
            Some(index) => index.count(),
            None => self
                .memory()
                .and_then(|history| history.sequenced.last_key_value())
                .map_or(0, |(&ordinal, _)| ordinal),
        }
    }

    pub(super) fn watched(&self) -> Vec<(Digest, Vec<u8>, Vec<H>)> {
        match self.index() {
            Some(index) => index.watched(),
            None => self
                .publications()
                .iter()
                .filter(|p| !p.ingested || !p.on_chain)
                .map(|p| (p.bid, p.payload.bytes(), p.handles.clone()))
                .collect(),
        }
    }

    pub(super) fn ingested(&self, bid: Digest) -> Option<bool> {
        match self.index() {
            Some(index) => index.ingested(bid),
            None => self
                .publications()
                .iter()
                .rev()
                .find(|p| p.bid == bid)
                .map(|p| p.ingested),
        }
    }

    pub(super) fn next_batch(&self) -> Option<Vec<u8>> {
        match self {
            Self::Validator {
                storage: ValidatorStorage::Disk { index, .. },
                ..
            } => {
                if index.in_flight() {
                    return None;
                }
                let blocks = index.unposted();
                (!blocks.is_empty()).then(|| Batch::encode_blocks(&blocks))
            }
            Self::Validator {
                storage: ValidatorStorage::Memory(history),
                ..
            } => {
                if self.in_flight().is_some() || history.signed.unposted.is_empty() {
                    return None;
                }
                let mut blocks = Vec::new();
                for block in &history.signed.unposted {
                    blocks.push(block.as_ref().clone());
                    if Batch::encoded_len(&blocks) > MAX_BATCH_BYTES && blocks.len() > 1 {
                        blocks.pop();
                        break;
                    }
                }
                Some(Batch::encode_blocks(&blocks))
            }
            _ => None,
        }
    }

    /// Keep the synced audit event ahead of either derived representation.
    pub(super) fn record(&mut self, event: Event<H>) {
        let mut offset = 0;
        if let Some(directory) = self.directory() {
            let mut line = serde_json::to_string(&event).expect("log events serialise");
            line.push('\n');
            let path = directory.join(LOG_FILE);
            let created = !path.exists();
            let written = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| {
                    file.write_all(line.as_bytes())?;
                    file.sync_all()?;
                    offset = file.metadata()?.len();
                    Ok(())
                })
                .and_then(|()| if created { sync_dir(directory) } else { Ok(()) });
            if let Err(error) = written {
                fatal("writing the publication log", error);
            }
        }
        let applied = match self {
            Self::Validator {
                storage: ValidatorStorage::Disk { index, .. },
                ..
            } => index.apply(event, offset),
            _ => self.apply(event),
        };
        if let Err(error) = applied {
            fatal("applying the publication log", error);
        }
    }

    pub(super) fn apply(&mut self, event: Event<H>) -> io::Result<()> {
        match self {
            Self::L1 { published, .. } => apply_memory(published, None, event),
            Self::Validator {
                storage: ValidatorStorage::Memory(history),
                ..
            } => apply_memory(&mut history.published, Some(&mut history.signed), event),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "memory events require an active memory representation",
            )),
        }
    }
}

fn apply_memory<H>(
    published: &mut Vec<Published<H>>,
    mut blocks: Option<&mut SignedHistory>,
    event: Event<H>,
) -> io::Result<()> {
    fn invalid(message: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }
    fn find<'a, H>(published: &'a mut [Published<H>], bid: &str) -> Option<&'a mut Published<H>> {
        let bid = hex::decode(bid).ok()?;
        published.iter_mut().rev().find(|p| p.bid[..] == bid[..])
    }
    match event {
        Event::Sequenced { block } => {
            let signed = blocks
                .as_mut()
                .ok_or_else(|| invalid("L1 log contains a sequenced block"))?;
            let encoded = hex::decode(block).expect("the log holds hex blocks");
            let block = L2Block::decode(&encoded).ok_or_else(|| invalid("bad sequenced block"))?;
            if let Some((held, _)) = signed.sequenced.get(&block.ordinal) {
                if held.as_ref() != &block {
                    return Err(invalid("conflicting signed ordinal in publisher log"));
                }
            } else {
                signed.bytes += block.encoded_len();
                let block = Arc::new(block);
                signed
                    .sequenced
                    .insert(block.ordinal, (block.clone(), None));
                signed.unposted.push(block);
            }
        }
        Event::Published { bytes } => {
            let bytes = hex::decode(bytes).expect("the log holds hex bundles");
            let payload = if let Some(batch) = Batch::decode(&bytes) {
                let signed = blocks
                    .as_mut()
                    .ok_or_else(|| invalid("L1 log contains a validator batch"))?;
                let mut bodies = Vec::with_capacity(batch.blocks.len());
                for block in &batch.blocks {
                    let Some((held, batch_index)) = signed.sequenced.get_mut(&block.ordinal) else {
                        return Err(invalid("batch missing its sequenced log record"));
                    };
                    if CarriedBlock::from(held.as_ref()) != *block {
                        return Err(invalid("batch conflicts with sequenced log record"));
                    }
                    bodies.push(held.clone());
                    *batch_index = Some(published.len());
                }
                let last = batch.blocks.last().expect("a batch holds a block").ordinal;
                signed.unposted.retain(|block| block.ordinal > last);
                Payload::Batch(bodies)
            } else {
                Payload::Bundle(bytes.clone())
            };
            published.push(Published {
                bid: hash_bytes(&bytes),
                payload,
                handles: Vec::new(),
                landed: Vec::new(),
                ingested: false,
                on_chain: true,
                sigils: OnceLock::new(),
            });
        }
        Event::Broadcast { bid, handle } => {
            if let Some(p) = find(published, &bid) {
                p.handles.push(handle);
            }
        }
        Event::Landed { bid, height } => {
            if let Some(p) = find(published, &bid) {
                p.landed.push(height);
                p.on_chain = true;
            }
        }
        Event::Ingested { bid } => {
            if let Some(p) = find(published, &bid) {
                p.ingested = true;
                p.sigils.take();
            }
        }
        Event::Reorg { fork } => reconcile(published, Some(fork)),
        Event::Reconciled { through } => reconcile(published, through),
    }
    Ok(())
}

fn reconcile<H>(published: &mut [Published<H>], through: Option<u32>) {
    for p in published {
        let before = p.landed.len();
        p.landed
            .retain(|height| through.is_some_and(|tip| *height <= tip));
        if p.landed.len() != before {
            p.on_chain = !p.landed.is_empty();
        }
    }
}
