//! Rebuildable index of the publisher event log: every bundle or batch
//! published and, under validator sequencing, every block sequenced. A
//! persisted publisher keeps it on disk beside the log, so historical bodies
//! stay in SQLite and normal startup reads only the log tail; an ephemeral
//! one keeps the same tables in memory.
use super::*;
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::DeserializeOwned;

/// The most payloads one [`Index::watched`] call returns: the newest
/// [`WATCHED_RECENT`], and a page of the older ones. A startup
/// reconciliation over a rebuilt ledger disconnects every payload ever
/// landed, and one that landed below the new scan start never lands again,
/// so the set can stay large for good. A payload the DA layer really loses
/// is a recent one, in flight or dropped by a reorganisation, so the newest
/// are looked for every round; the older ones are paged through in id order,
/// starting over after the last page, so each round's bodies and DA lookups
/// are bounded and none is left unchecked.
pub(super) const MAX_WATCHED: usize = 32;
const WATCHED_RECENT: usize = MAX_WATCHED / 2;

const CURRENT_CARRIERS_QUERY: &str = "SELECT carriers.handle FROM batches JOIN carriers ON carriers.batch=batches.id AND carriers.generation=batches.id WHERE batches.bid=?";
const WATCHED_RECENT_QUERY: &str = "SELECT id,bid,body,handles FROM batches WHERE ingested=0 OR on_chain=0 ORDER BY id DESC LIMIT ?";
const WATCHED_PAGE_QUERY: &str = "SELECT id,bid,body,handles FROM batches WHERE (ingested=0 OR on_chain=0) AND id>? AND id<? ORDER BY id LIMIT ?";
const CARRIED_QUERY: &str =
    "SELECT body FROM batches JOIN carriers ON carriers.batch=batches.id WHERE carriers.handle=?";
const RECONCILE_ABOVE_QUERY: &str = "SELECT EXISTS(SELECT 1 FROM batches WHERE max_landing>?1) OR EXISTS(SELECT 1 FROM carriers WHERE scanned>?1)";
const RECONCILE_ANY_QUERY: &str = "SELECT EXISTS(SELECT 1 FROM batches WHERE max_landing IS NOT NULL) OR EXISTS(SELECT 1 FROM carriers WHERE scanned IS NOT NULL)";

/// SQLite schema version of the cache rebuilt from the publisher log.
const INDEX_FORMAT: u32 = 1;

/// The newest ordinal, how many blocks are open, and the oldest open one
/// with whether it is in no batch yet, in one statement, so one consistent
/// read. A block is open when it is in no batch (`unposted` finds those, the
/// newest few), or its batch is not ingested or not on chain
/// (`watched_active` finds those batches). The listing also counts a batch
/// with no landing as open; one that is ingested and on chain always has a
/// landing (a batch is ingested only once a landing of it is recorded, and a
/// reorganisation that removes its last landing clears `on_chain`), so the
/// two agree while reading only those indexes, never the settled history.
/// With a single `MIN`, SQLite takes the bare `sequenced` from the row
/// holding the minimum.
const SUMMARY_QUERY: &str = "WITH open(ordinal,sequenced) AS (SELECT ordinal,1 FROM blocks WHERE batch IS NULL UNION ALL SELECT b.ordinal,0 FROM batches p JOIN blocks b ON b.batch=p.bid WHERE p.ingested=0 OR p.on_chain=0) SELECT (SELECT COALESCE(MAX(ordinal),0) FROM blocks),COUNT(*),MIN(ordinal),sequenced FROM open";

/// The connection, the sequencing mode, and the id [`Index::watched`] last
/// paged to.
pub(super) struct Index(Connection, Sequencing, std::cell::Cell<i64>);
/// A sequenced block or batch in the log does not decode.
const UNREADABLE_LOG: &str = "the publisher log holds a block or batch this version cannot read";

fn io<T>(result: rusqlite::Result<T>) -> io::Result<T> {
    result.map_err(|e| io::Error::other(format!("publisher index: {e}")))
}
// JSON object member order is not part of a DA handle's value. Sorting
// recursively also keeps keys stable if serde_json enables preserve_order.
fn carrier_key(handle: &impl Serialize) -> io::Result<String> {
    fn ordered(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(object) => {
                let mut entries: Vec<_> = object.into_iter().collect();
                entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                serde_json::Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key, ordered(value)))
                        .collect(),
                )
            }
            serde_json::Value::Array(array) => {
                serde_json::Value::Array(array.into_iter().map(ordered).collect())
            }
            scalar => scalar,
        }
    }
    let value = serde_json::to_value(handle).map_err(io::Error::other)?;
    serde_json::to_string(&ordered(value)).map_err(io::Error::other)
}

impl Index {
    /// The index in `dir`, or one in memory. The `batches` table holds every
    /// payload published: batches, or bundles under L1 sequencing.
    pub fn open(dir: Option<&Path>, sequencing: Sequencing) -> io::Result<Self> {
        let mut db = io(match dir {
            Some(dir) => Connection::open(dir.join("publisher-index.sqlite")),
            None => Connection::open_in_memory(),
        })?;
        let version: u32 = io(db.query_row("PRAGMA user_version", [], |r| r.get(0)))?;
        let initialized: bool = io(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite_%')",
            [],
            |r| r.get(0),
        ))?;
        io(db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;"))?;
        if !initialized || version != INDEX_FORMAT {
            // Only create the current derived schema. An index of another
            // format is emptied, never migrated: the caller rebuilds it from
            // the log, which with the pending queue remains the source of
            // truth and is not touched here.
            let tx = io(db.transaction())?;
            let stale = {
                let mut stmt = io(tx.prepare(
                    "SELECT type,name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY type='table'",
                ))?;
                let rows =
                    io(stmt
                        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))))?;
                io(rows.collect::<rusqlite::Result<Vec<_>>>())?
            };
            for (kind, name) in stale {
                let name = name.replace('"', "\"\"");
                io(tx.execute_batch(&format!("DROP {kind} IF EXISTS \"{name}\"")))?;
            }
            io(tx.execute_batch("CREATE TABLE progress (id INTEGER PRIMARY KEY CHECK(id=1), offset INTEGER NOT NULL);
                INSERT INTO progress VALUES (1,0);
                CREATE TABLE blocks (ordinal INTEGER PRIMARY KEY, body BLOB NOT NULL, batch TEXT);
                CREATE INDEX unposted ON blocks(batch,ordinal);
                CREATE TABLE batches (id INTEGER PRIMARY KEY, bid TEXT UNIQUE, body BLOB, handles TEXT NOT NULL DEFAULT '[]', landed TEXT NOT NULL DEFAULT '[]', ingested INTEGER NOT NULL DEFAULT 0, refused TEXT, accepted TEXT, on_chain INTEGER NOT NULL DEFAULT 1, max_landing INTEGER);
                CREATE INDEX unconfirmed ON batches(id) WHERE ingested=0;
                CREATE INDEX watched_active ON batches(id) WHERE ingested=0 OR on_chain=0;
                CREATE INDEX landed_height ON batches(max_landing) WHERE max_landing IS NOT NULL;
                CREATE TABLE carriers(handle TEXT NOT NULL, batch INTEGER NOT NULL, generation INTEGER, scanned INTEGER, PRIMARY KEY(handle,batch));
                CREATE INDEX carrier_scans ON carriers(scanned) WHERE scanned IS NOT NULL;
                CREATE INDEX carrier_batches ON carriers(batch,generation);"))?;
            io(tx.pragma_update(None, "user_version", INDEX_FORMAT))?;
            io(tx.commit())?;
        }
        Ok(Self(db, sequencing, std::cell::Cell::new(0)))
    }
    pub fn sequencing(&self) -> Sequencing {
        self.1
    }
    /// Start a transaction for several [`Self::apply`] calls, so replaying a
    /// long log syncs once; [`Self::commit`] ends it.
    pub fn begin(&self) -> io::Result<()> {
        io(self.0.execute_batch("BEGIN"))
    }
    pub fn commit(&self) -> io::Result<()> {
        io(self.0.execute_batch("COMMIT"))
    }
    pub fn offset(&self) -> io::Result<u64> {
        io(self
            .0
            .query_row("SELECT offset FROM progress", [], |r| r.get(0)))
    }
    /// Check the signatures `event` holds, read back from the log, before
    /// [`Self::apply`] indexes it, each over the root of the logged block
    /// that reached its sigil's count, else the root `roots` (the ledger)
    /// has there. Followers check a block only by the aggregate of the batch
    /// posting it, which other responses with the same weighted sum satisfy
    /// as well, and the record serves each signature: so each sigil of a
    /// sequenced block is checked, and a batch's aggregate over its blocks.
    /// A count neither has a root at is past a ledger behind the log, whose
    /// replay checks the block (`Ledger::apply_block`); what does not decode
    /// is left to [`Self::apply`] to refuse.
    pub fn check_signatures<H>(
        &self,
        event: &Event<H>,
        roots: &impl AnchorRoots,
    ) -> io::Result<()> {
        // Each count is looked up once: the sigils of an event share few
        // anchors, and a logged block's root is read by decoding the whole
        // block. Neither the index nor `roots` changes during the call.
        let found = std::cell::RefCell::new(std::collections::HashMap::new());
        let roots = |n: u64| {
            *found.borrow_mut().entry(n).or_insert_with(|| {
                (n.checked_sub(1).and_then(|ordinal| self.block(ordinal)))
                    .map(|block| block.root)
                    .or_else(|| roots.root_at(n))
            })
        };
        let refusal = match event {
            Event::Sequenced { block } => (hex::decode(block).ok())
                .and_then(|bytes| L2Block::decode(&bytes))
                .is_some_and(|block| {
                    !(block.sigils.iter())
                        .all(|sigil| roots(sigil.anchor).is_none_or(|root| sigil.verify(&root)))
                })
                .then_some("invalid sigil signature in a sequenced block of the publisher log"),
            Event::Published { bytes } if self.1 == Sequencing::Validator => (hex::decode(bytes)
                .ok())
            .and_then(|bytes| Batch::decode(&bytes))
            .is_some_and(|batch| batch.has_anchor_roots(&roots) && !batch.verify_accounts(&roots))
            .then_some("batch missing or conflicting sequenced record"),
            _ => None,
        };
        refusal.map_or(Ok(()), |refusal| {
            Err(io::Error::new(io::ErrorKind::InvalidData, refusal))
        })
    }

    pub fn apply<H: Serialize + DeserializeOwned>(
        &mut self,
        event: Event<H>,
        offset: u64,
    ) -> io::Result<()> {
        // A savepoint is a transaction of its own outside `begin`.
        let tx = io(self.0.savepoint())?;
        if let Event::Reconciled { through } = &event
            && self.1 == Sequencing::L1
        {
            // Older publishers logged ingestion before checkpointing, when only
            // the newest bundle could be outstanding. Restore that receipt if
            // reconciliation removes all evidence of its landing.
            io(tx.execute(
                "UPDATE batches SET ingested=0 WHERE id=(SELECT MAX(id) FROM batches)
                AND max_landing IS NOT NULL AND NOT EXISTS
                (SELECT 1 FROM json_each(batches.landed) WHERE value<=?)",
                [through.map(i64::from).unwrap_or(-1)],
            ))?;
        }
        match event {
            // Checked when the log is opened; nothing to index.
            Event::Version { .. } => {}
            Event::Sequenced { block } => {
                if self.1 == Sequencing::L1 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "L1 log contains a sequenced block",
                    ));
                }
                let bytes =
                    hex::decode(block).map_err(|_| io::Error::other("bad logged block hex"))?;
                let block = L2Block::decode(&bytes).ok_or_else(|| unreplayable(UNREADABLE_LOG))?;
                let held: Option<Vec<u8>> = io(tx
                    .query_row(
                        "SELECT body FROM blocks WHERE ordinal=?",
                        [block.ordinal],
                        |r| r.get(0),
                    )
                    .optional())?;
                if held.as_ref().is_some_and(|held| held != &bytes) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "conflicting signed ordinal in publisher log",
                    ));
                }
                io(tx.execute(
                    "INSERT OR IGNORE INTO blocks(ordinal,body) VALUES (?,?)",
                    params![block.ordinal, bytes],
                ))?;
            }
            Event::Published { bytes } => {
                let bytes = hex::decode(bytes)
                    .map_err(|_| io::Error::other("bad logged publication hex"))?;
                let bid = hex::encode(hash(Untagged, &[&bytes]));
                // A batch posts sequenced blocks; an L1 bundle stands alone.
                if self.1 == Sequencing::Validator {
                    let batch =
                        Batch::decode(&bytes).ok_or_else(|| unreplayable(UNREADABLE_LOG))?;
                    let conflicting = || {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "batch missing or conflicting sequenced record",
                        )
                    };
                    for block in &batch.blocks {
                        let held: Option<Vec<u8>> = io(tx
                            .query_row(
                                "SELECT body FROM blocks WHERE ordinal=?",
                                [block.ordinal],
                                |r| r.get(0),
                            )
                            .optional())?;
                        let held = held
                            .as_deref()
                            .and_then(L2Block::decode)
                            .ok_or_else(conflicting)?;
                        if &CarriedBlock::from(&held) != block {
                            return Err(conflicting());
                        }
                    }
                    for block in &batch.blocks {
                        io(tx.execute(
                            "UPDATE blocks SET batch=? WHERE ordinal=?",
                            params![bid, block.ordinal],
                        ))?;
                    }
                }
                let held: Option<i64> = io(tx
                    .query_row("SELECT id FROM batches WHERE bid=?", [&bid], |r| r.get(0))
                    .optional())?;
                match held {
                    // Signing is deterministic, so the same sigils bundled
                    // again are the same publication: it is the newest and in
                    // flight again, and must travel in a new transaction. Its
                    // earlier landings belong to the earlier publication, and
                    // would otherwise pass for this one having been scanned.
                    // An acceptance on record stays: the same bytes are the
                    // same records, and the ledger's root still proves them.
                    Some(id) => {
                        let newest: i64 =
                            io(tx.query_row("SELECT MAX(id)+1 FROM batches", [], |r| r.get(0)))?;
                        io(tx.execute(
                            "UPDATE batches SET id=?,ingested=0,refused=NULL,handles='[]',landed='[]',max_landing=NULL,on_chain=1 WHERE id=?",
                            params![newest, id],
                        ))?;
                        io(tx.execute(
                            "UPDATE carriers SET batch=? WHERE batch=?",
                            params![newest, id],
                        ))?;
                    }
                    None => {
                        io(tx.execute(
                            "INSERT INTO batches(bid,body) VALUES (?,?)",
                            params![bid, bytes],
                        ))?;
                    }
                }
            }
            Event::Broadcast { bid, handle } => {
                let held: Option<String> = io(tx
                    .query_row("SELECT handles FROM batches WHERE bid=?", [&bid], |r| {
                        r.get(0)
                    })
                    .optional())?;
                if let Some(held) = held {
                    let mut handles: Vec<H> =
                        serde_json::from_str(&held).map_err(io::Error::other)?;
                    let encoded = carrier_key(&handle)?;
                    // A carrier belongs to the generation it was sent for,
                    // which a later one of the same bytes does not change.
                    io(tx.execute("INSERT INTO carriers(handle,batch,generation) SELECT ?,id,id FROM batches WHERE bid=? ON CONFLICT(handle,batch) DO UPDATE SET generation=excluded.generation", params![encoded,bid]))?;
                    handles.push(handle);
                    io(tx.execute(
                        "UPDATE batches SET handles=? WHERE bid=?",
                        params![
                            serde_json::to_string(&handles).map_err(io::Error::other)?,
                            bid
                        ],
                    ))?;
                }
            }
            Event::Landed { bid, height } => {
                let held: Option<String> = io(tx
                    .query_row("SELECT landed FROM batches WHERE bid=?", [&bid], |r| {
                        r.get(0)
                    })
                    .optional())?;
                if let Some(held) = held {
                    let mut landed: Vec<u32> =
                        serde_json::from_str(&held).map_err(io::Error::other)?;
                    landed.push(height);
                    io(tx.execute(
                        "UPDATE batches SET landed=?,max_landing=?,on_chain=1 WHERE bid=?",
                        params![
                            serde_json::to_string(&landed).map_err(io::Error::other)?,
                            landed.iter().max().copied(),
                            bid
                        ],
                    ))?;
                }
            }
            Event::Carried {
                bid,
                handle,
                generation,
                height,
            } => {
                let encoded = carrier_key(&handle)?;
                io(tx.execute(
                    // Keyed by the payload too: a txid does not commit to the
                    // witness, so carriers of two payloads can share it.
                    "INSERT INTO carriers(handle,batch,generation,scanned) SELECT ?,id,?,? FROM batches WHERE bid=? ON CONFLICT(handle,batch) DO UPDATE SET generation=excluded.generation,scanned=excluded.scanned",
                    params![encoded, generation as i64, height, bid],
                ))?;
            }
            Event::Ingested {
                bid,
                refused,
                accepted,
            } => {
                io(tx.execute(
                    "UPDATE batches SET ingested=1,refused=?,accepted=COALESCE(?,accepted) WHERE bid=?",
                    params![refused, accepted, bid],
                ))?;
            }
            Event::Reorg { fork }
            | Event::Reconciled {
                through: Some(fork),
            } => {
                io(tx.execute("UPDATE carriers SET scanned=NULL WHERE scanned>?", [fork]))?;
                // Only recent landings can change during a resumable reorg;
                // the SQL predicate avoids loading historical batch bodies.
                let rows = {
                    let mut stmt =
                        io(tx.prepare("SELECT bid,landed FROM batches WHERE max_landing>?"))?;
                    let rows = io(stmt.query_map([fork], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }))?;
                    io(rows.collect::<rusqlite::Result<Vec<_>>>())?
                };
                for (bid, held) in rows {
                    let mut landed: Vec<u32> =
                        serde_json::from_str(&held).map_err(io::Error::other)?;
                    landed.retain(|height| *height <= fork);
                    io(tx.execute(
                        "UPDATE batches SET landed=?,max_landing=?,on_chain=? WHERE bid=?",
                        params![
                            serde_json::to_string(&landed).map_err(io::Error::other)?,
                            landed.iter().max().copied(),
                            !landed.is_empty(),
                            bid
                        ],
                    ))?;
                }
            }
            Event::Reconciled { through: None } => {
                io(tx.execute(
                    "UPDATE carriers SET scanned=NULL WHERE scanned IS NOT NULL",
                    [],
                ))?;
                io(tx.execute(
                    "UPDATE batches SET landed='[]',max_landing=NULL,on_chain=0 WHERE max_landing IS NOT NULL",
                    [],
                ))?;
            }
        }
        io(tx.execute("UPDATE progress SET offset=?", [offset]))?;
        io(tx.commit())
    }
    /// The bytes of every body held: blocks, and the payloads published.
    #[cfg(test)]
    pub fn body_bytes(&self) -> usize {
        self.0
            .query_row(
                "SELECT (SELECT COALESCE(SUM(LENGTH(body)),0) FROM blocks)+(SELECT COALESCE(SUM(LENGTH(body)),0) FROM batches)",
                [],
                |r| r.get(0),
            )
            .expect("publisher index size")
    }
    pub fn count(&self) -> u64 {
        self.0
            .query_row("SELECT COALESCE(MAX(ordinal),0) FROM blocks", [], |r| {
                r.get(0)
            })
            .expect("publisher index count")
    }
    pub fn block(&self, ordinal: u64) -> Option<L2Block> {
        let bytes: Option<Vec<u8>> = self
            .0
            .query_row("SELECT body FROM blocks WHERE ordinal=?", [ordinal], |r| {
                r.get(0)
            })
            .optional()
            .expect("publisher block lookup");
        bytes.and_then(|bytes| L2Block::decode(&bytes))
    }
    /// L1 bundles awaiting ingestion, in publication order.
    pub fn in_flight_bundles<H: DeserializeOwned>(&self, limit: i64) -> Vec<InFlight<H>> {
        let mut stmt = self
            .0
            .prepare("SELECT body,handles FROM batches WHERE ingested=0 ORDER BY id LIMIT ?")
            .expect("in-flight query");
        stmt.query_map([limit], |r| {
            let handles: String = r.get(1)?;
            Ok(InFlight {
                bytes: r.get(0)?,
                handles: serde_json::from_str(&handles).expect("handles"),
            })
        })
        .expect("in-flight bundles")
        .map(|row| row.expect("in-flight bundle"))
        .collect()
    }
    pub fn unposted_count(&self) -> usize {
        self.0
            .query_row("SELECT COUNT(*) FROM blocks WHERE batch IS NULL", [], |r| {
                r.get(0)
            })
            .expect("publisher unposted count")
    }
    pub fn unposted(&self) -> Vec<L2Block> {
        let mut stmt = self
            .0
            .prepare("SELECT body FROM blocks WHERE batch IS NULL ORDER BY ordinal LIMIT 2048")
            .expect("publisher unposted query");
        let mut blocks = Vec::new();
        let mut bytes = Batch::encoded_len::<L2Block>(&[]);
        let mut rows = stmt.query([]).expect("publisher unposted rows");
        while let Some(row) = rows.next().expect("publisher unposted read") {
            let body: Vec<u8> = row.get(0).expect("publisher unposted body");
            let block = L2Block::decode(&body).expect("indexed block");
            if bytes + block.carried_len() > MAX_BATCH_BYTES && !blocks.is_empty() {
                break;
            }
            bytes += block.carried_len();
            blocks.push(block);
        }
        blocks
    }
    pub fn listing<H: DeserializeOwned>(
        &self,
        before: Option<u64>,
        limit: usize,
    ) -> Vec<SequencedBlock<H>> {
        let mut stmt = self.0.prepare("SELECT b.body,p.handles,p.landed,p.ingested,p.on_chain FROM blocks b LEFT JOIN batches p ON b.batch=p.bid WHERE ordinal<? ORDER BY ordinal DESC LIMIT ?").expect("publisher page query");
        let mut rows = stmt
            .query(params![
                before.unwrap_or(i64::MAX as u64).min(i64::MAX as u64),
                (limit as u64).min(i64::MAX as u64)
            ])
            .expect("publisher page rows");
        let mut page = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next().expect("publisher page read") {
            let body: Vec<u8> = row.get(0).expect("publisher page body");
            if bytes + body.len() > MAX_BATCH_BYTES && !page.is_empty() {
                break;
            }
            bytes += body.len();
            let handles: Option<String> = row.get(1).expect("publisher page handles");
            let posting = if let Some(handles) = handles {
                let handles = serde_json::from_str(&handles).expect("indexed handles");
                let landed: Vec<u32> =
                    serde_json::from_str(&row.get::<_, String>(2).expect("landed"))
                        .expect("indexed heights");
                if row.get::<_, bool>(3).expect("ingested")
                    && row.get::<_, bool>(4).expect("on chain")
                    && !landed.is_empty()
                {
                    Posting::Landed {
                        handles,
                        height: *landed.last().expect("nonempty"),
                    }
                } else {
                    Posting::Posted { handles }
                }
            } else {
                Posting::Sequenced
            };
            page.push(SequencedBlock {
                block: L2Block::decode(&body).expect("indexed block"),
                posting,
            });
        }
        page
    }
    /// Where the blocks [`Self::listing`] lists stand, read at once: the
    /// newest ordinal (0 when none), how many are not landed, and the oldest
    /// of those with whether it is in no batch yet.
    pub fn summary(&self) -> Summary {
        let (newest, open, oldest, sequenced): (u64, u64, Option<u64>, Option<bool>) = self
            .0
            .query_row(SUMMARY_QUERY, [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .expect("publisher summary");
        Summary {
            newest,
            open,
            oldest_open: oldest.map(|ordinal| (ordinal, sequenced == Some(true))),
        }
    }
    /// The payloads to look for on the DA layer, oldest first: the newest
    /// [`WATCHED_RECENT`] of those not ingested or disconnected,
    /// and the next page of the older ones. Successive
    /// calls page through all the older ones and start over. At most
    /// [`MAX_WATCHED`] in all.
    pub fn watched<H: DeserializeOwned>(&self) -> Vec<(Digest, Vec<u8>, Vec<H>)> {
        type Row = (i64, String, Vec<u8>, String);
        let row = |r: &rusqlite::Row| -> rusqlite::Result<Row> {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        };
        let rows = |query: &str, parameters: &[i64]| -> Vec<Row> {
            let mut stmt = self.0.prepare(query).expect("publisher watched query");
            stmt.query_map(rusqlite::params_from_iter(parameters), row)
                .expect("watched rows")
                .map(|row| row.expect("watched row"))
                .collect()
        };
        let mut recent = rows(WATCHED_RECENT_QUERY, &[WATCHED_RECENT as i64]);
        recent.reverse();
        let mut watched = Vec::new();
        if recent.len() == WATCHED_RECENT {
            let page = MAX_WATCHED - WATCHED_RECENT;
            watched = rows(
                WATCHED_PAGE_QUERY,
                &[self.2.get(), recent[0].0, page as i64],
            );
            // A short page is the last one: start over next time.
            self.2.set(match watched.last() {
                Some(last) if watched.len() == page => last.0,
                _ => 0,
            });
        }
        watched.extend(recent);
        watched
            .into_iter()
            .map(|(_, bid, body, handles)| {
                (
                    hex::decode(bid).expect("bid").try_into().expect("digest"),
                    body,
                    serde_json::from_str(&handles).expect("handles"),
                )
            })
            .collect()
    }
    /// Whether `handle` is among those recorded for payload `bid`.
    pub fn has_handle<H: Serialize>(&self, bid: Digest, handle: &H) -> bool {
        let handle = serde_json::to_value(handle).expect("DA handles serialize");
        let held: Option<String> = self
            .0
            .query_row(
                "SELECT handles FROM batches WHERE bid=?",
                [hex::encode(bid)],
                |r| r.get(0),
            )
            .optional()
            .expect("batch lookup");
        held.is_some_and(|held| {
            serde_json::from_str::<Vec<serde_json::Value>>(&held)
                .expect("handles")
                .contains(&handle)
        })
    }
    /// Which publication of payload `bid` is the current one: a number that
    /// grows each time the same bytes are published again, as the log
    /// replays to the same numbers. See [`NullifierDa::publish`].
    ///
    /// [`NullifierDa::publish`]: crate::da::NullifierDa::publish
    pub fn generation(&self, bid: Digest) -> Option<u64> {
        self.0
            .query_row(
                "SELECT id FROM batches WHERE bid=?",
                [hex::encode(bid)],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .expect("batch lookup")
            .map(|id| id as u64)
    }
    /// The generation carrier `handle` of payload `bid` was sent or
    /// scanned for, as the log has it (see [`Self::generation`]). A handle
    /// logged for another payload is no answer: a txid does not commit to
    /// the witness.
    pub fn carrier_generation(&self, handle: &str, bid: Digest) -> Option<u64> {
        let key = carrier_key(&handle).expect("a string serialises");
        self.0
            .query_row(
                "SELECT carriers.generation FROM carriers JOIN batches ON carriers.batch=batches.id WHERE carriers.handle=? AND batches.bid=?",
                params![key, hex::encode(bid)],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .expect("carrier lookup")
            .flatten()
            .map(|generation| generation as u64)
    }
    /// The DA height a still-standing scan of carrier `handle` of payload
    /// `bid` was logged at: a scan of another payload under the same handle
    /// is no answer (see [`Self::carrier_generation`]).
    pub fn carrier_scanned(&self, handle: &str, bid: Digest) -> Option<u32> {
        let key = carrier_key(&handle).expect("a string serialises");
        self.0
            .query_row(
                "SELECT carriers.scanned FROM carriers JOIN batches ON carriers.batch=batches.id WHERE carriers.handle=? AND batches.bid=?",
                params![key, hex::encode(bid)],
                |r| r.get::<_, Option<u32>>(0),
            )
            .optional()
            .expect("carrier lookup")
            .flatten()
    }
    /// The carriers of payload `bid`'s current generation that scanned
    /// blocks name as strings, whether a broadcast was answered with them
    /// or only a scan, standing or since dropped, found them: what a retry
    /// asks about besides the handles its broadcasts were answered with.
    /// Kept apart from those, which a backend may shape otherwise.
    pub fn current_carriers(&self, bid: Digest) -> Vec<String> {
        let mut stmt = self
            .0
            .prepare(CURRENT_CARRIERS_QUERY)
            .expect("carrier query");
        (stmt.query_map([hex::encode(bid)], |r| r.get::<_, String>(0)))
            .expect("carriers")
            .filter_map(|key| serde_json::from_str(&key.expect("carrier")).ok())
            .collect()
    }
    /// Whether a logged landing of this payload still stands.
    pub fn landed(&self, bid: Digest) -> bool {
        self.0
            .query_row(
                "SELECT max_landing IS NOT NULL FROM batches WHERE bid=?",
                [hex::encode(bid)],
                |r| r.get(0),
            )
            .optional()
            .expect("batch lookup")
            .unwrap_or(false)
    }
    /// The root under which this payload's ingestion was logged with the
    /// evidence that the ledger refused all of it for good
    /// ([`Event::Ingested`]): `None` when it accepted a sigil, and when
    /// nothing is known, as for an ingestion logged at startup.
    pub fn refused_under(&self, bid: Digest) -> Option<Digest> {
        let root: Option<String> = self
            .0
            .query_row(
                "SELECT refused FROM batches WHERE bid=? AND ingested=1",
                [hex::encode(bid)],
                |r| r.get(0),
            )
            .optional()
            .expect("batch lookup")
            .flatten();
        root.and_then(|root| <[u8; 32]>::try_from(hex::decode(root).ok()?).ok())
    }
    /// The root under which an ingestion of this payload was logged as
    /// having had a sigil accepted ([`Event::Ingested`]), if one was.
    pub fn accepted_under(&self, bid: Digest) -> Option<Digest> {
        let root: Option<String> = self
            .0
            .query_row(
                "SELECT accepted FROM batches WHERE bid=?",
                [hex::encode(bid)],
                |r| r.get(0),
            )
            .optional()
            .expect("batch lookup")
            .flatten();
        root.and_then(|root| <[u8; 32]>::try_from(hex::decode(root).ok()?).ok())
    }
    /// The bodies of the ingested payloads a copy of which landed in DA
    /// block `height`.
    pub fn ingested_landed_at(&self, height: u32) -> Vec<Vec<u8>> {
        let mut stmt = self
            .0
            .prepare(
                "SELECT body FROM batches WHERE ingested=1 AND body IS NOT NULL
                AND max_landing>=?1 AND EXISTS (SELECT 1 FROM json_each(batches.landed) WHERE value=?1)",
            )
            .expect("unaccepted landing query");
        stmt.query_map([height], |r| r.get(0))
            .expect("unaccepted landings")
            .map(|row| row.expect("unaccepted landing"))
            .collect()
    }
    pub fn ingested(&self, bid: Digest) -> Option<bool> {
        self.0
            .query_row(
                "SELECT ingested FROM batches WHERE bid=?",
                [hex::encode(bid)],
                |r| r.get(0),
            )
            .optional()
            .expect("batch lookup")
    }
    pub fn needs_reconcile(&self, through: Option<u32>) -> io::Result<bool> {
        match through {
            Some(height) => io(self
                .0
                .query_row(RECONCILE_ABOVE_QUERY, [height], |r| r.get(0))),
            None => io(self.0.query_row(RECONCILE_ANY_QUERY, [], |r| r.get(0))),
        }
    }
    pub fn carried<H: Serialize>(&self, handle: &H) -> Option<Vec<u8>> {
        let handle = carrier_key(handle).expect("DA handles serialize");
        self.0
            .query_row(CARRIED_QUERY, [handle], |r| r.get(0))
            .optional()
            .expect("indexed carrier lookup")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::da::memory::MemoryHandle;

    fn populated_index(tag: &str) -> (std::path::PathBuf, String, MemoryHandle) {
        let dir = std::env::temp_dir().join(format!("glass-index-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let index = Index::open(Some(&dir), Sequencing::Validator).unwrap();
        let string_handle = "txid containing \\\"quotes\\\" and Unicode 硬币".to_string();
        let object_handle = MemoryHandle {
            height: 4,
            hash: [4; 32],
        };
        let handles = [
            serde_json::to_string(&vec![string_handle.clone()]).unwrap(),
            serde_json::to_string(&vec![object_handle]).unwrap(),
            serde_json::to_string(&vec![string_handle.clone()]).unwrap(),
        ];
        for (i, (handles, landed)) in handles.iter().zip(["[10,3]", "[]", "[4]"]).enumerate() {
            index.0.execute("INSERT INTO batches(id,bid,body,handles,landed,ingested,on_chain,max_landing) VALUES (?,?,?,?,?,1,1,?)",params![i+1,hex::encode([i as u8;32]),vec![i as u8],handles,landed, [Some(10),None,Some(4)][i]]).unwrap();
        }
        for (handle, batch) in [
            (carrier_key(&string_handle).unwrap(), 3),
            (carrier_key(&object_handle).unwrap(), 2),
        ] {
            index
                .0
                .execute(
                    "INSERT INTO carriers(handle,batch) VALUES (?,?)",
                    params![handle, batch],
                )
                .unwrap();
        }
        drop(index);
        (dir, string_handle, object_handle)
    }

    fn plan(db: &Connection, query: &str, parameters: impl rusqlite::Params) -> Vec<String> {
        let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {query}")).unwrap();
        statement
            .query_map(parameters, |row| row.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// A reconciliation with no scan cursor disconnects every landed payload
    /// at once, and those below the new scan start never land again. Each
    /// round watches the newest, the one in flight among them, and one page
    /// of the older ones; successive rounds reach every older payload.
    #[test]
    fn a_full_reconciliation_is_watched_a_bounded_page_at_a_time() {
        let mut index = Index::open(None, Sequencing::L1).unwrap();
        let page = MAX_WATCHED - WATCHED_RECENT;
        let total = 2 * page + 5 + WATCHED_RECENT;
        let bid = |i: usize| hex::encode(hash(Untagged, &[&[i as u8]]));
        for i in 0..total {
            let published = Event::<String>::Published {
                bytes: hex::encode([i as u8]),
            };
            index.apply(published, 0).unwrap();
            let landed = Event::<String>::Landed {
                bid: bid(i),
                height: i as u32,
            };
            index.apply(landed, 0).unwrap();
            if i + 1 < total {
                index
                    .apply(
                        Event::<String>::Ingested {
                            bid: bid(i),
                            refused: None,
                            accepted: None,
                        },
                        0,
                    )
                    .unwrap();
            }
        }
        let bodies = |index: &Index| -> Vec<usize> {
            index
                .watched::<String>()
                .into_iter()
                .map(|(_, body, _)| body[0] as usize)
                .collect()
        };
        assert_eq!(bodies(&index), [total - 1], "the one in flight");
        assert_eq!(bodies(&index), [total - 1], "every round");
        index
            .apply(Event::<String>::Reconciled { through: None }, 0)
            .unwrap();
        let recent: Vec<usize> = (total - WATCHED_RECENT..total).collect();
        let with_recent = |older: std::ops::Range<usize>| -> Vec<usize> {
            older.chain(recent.iter().copied()).collect()
        };
        // Nothing lands again, and every older payload is still reached in
        // turn, the newest beside each page.
        for _ in 0..2 {
            assert_eq!(bodies(&index), with_recent(0..page));
            assert_eq!(bodies(&index), with_recent(page..2 * page));
            assert_eq!(bodies(&index), with_recent(2 * page..2 * page + 5));
        }
        // The newest are looked for whichever page the older ones are on.
        assert_eq!(bodies(&index), with_recent(0..page));
        assert_eq!(bodies(&index), with_recent(page..2 * page));
        // A payload that lands again leaves the pages.
        let relanded = Event::<String>::Landed {
            bid: bid(2 * page),
            height: 0,
        };
        index.apply(relanded, 0).unwrap();
        assert_eq!(bodies(&index), with_recent(2 * page + 1..2 * page + 5));
    }

    /// At an exact page boundary, wrapping must still watch the in-flight
    /// payload even when no historical row remains after the cursor.
    #[test]
    fn in_flight_remains_watched_when_a_full_page_wraps() {
        for total in [MAX_WATCHED, 2 * MAX_WATCHED] {
            let mut index = Index::open(None, Sequencing::L1).unwrap();
            let bid = |i: usize| hex::encode(hash(Untagged, &[&[i as u8]]));
            for i in 0..total {
                index
                    .apply(
                        Event::<String>::Published {
                            bytes: hex::encode([i as u8]),
                        },
                        0,
                    )
                    .unwrap();
                index
                    .apply(
                        Event::<String>::Landed {
                            bid: bid(i),
                            height: i as u32,
                        },
                        0,
                    )
                    .unwrap();
                if i + 1 < total {
                    index
                        .apply(
                            Event::<String>::Ingested {
                                bid: bid(i),
                                refused: None,
                                accepted: None,
                            },
                            0,
                        )
                        .unwrap();
                }
            }
            index
                .apply(Event::<String>::Reconciled { through: None }, 0)
                .unwrap();
            let newest = hash(Untagged, &[&[(total - 1) as u8]]);
            for round in 0..6 {
                let watched = index.watched::<String>();
                assert_eq!(
                    watched.iter().filter(|(bid, ..)| *bid == newest).count(),
                    1,
                    "round {round} with {total} active payloads must watch the in-flight payload once"
                );
                assert!(watched.len() <= MAX_WATCHED);
            }
        }
    }

    /// A logged block or batch that does not decode stops startup with the
    /// operator's next step: the log is signed history, never skipped.
    #[test]
    fn an_unreadable_logged_block_or_batch_names_the_recovery() {
        let mut index = Index::open(None, Sequencing::Validator).unwrap();
        for event in [
            Event::<String>::Sequenced { block: "00".into() },
            Event::<String>::Published { bytes: "00".into() },
        ] {
            let error = index.apply(event, 0).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(
                error.to_string().contains("restore it from a backup"),
                "{error}"
            );
        }
        assert_eq!(index.count(), 0);
        assert!(index.watched::<String>().is_empty());
    }

    /// The index is derived from the log: one of another format is emptied
    /// for the caller to rebuild, one that is not SQLite at all is refused as
    /// found, and neither touches the signed log or the queue.
    #[test]
    fn an_incompatible_index_is_emptied_and_a_corrupt_one_refused_without_touching_signed_state() {
        // Include the last pre-publication schema.
        for version in [0, INDEX_FORMAT + 1, 14] {
            let (dir, _, _) = populated_index(&format!("refuse-{version}"));
            let log = dir.join(LOG_FILE);
            let queue = dir.join(QUEUE_FILE);
            std::fs::write(&log, b"signed audit log must survive").unwrap();
            std::fs::write(&queue, b"pending signed state must survive").unwrap();
            let path = dir.join("publisher-index.sqlite");
            let db = Connection::open(&path).unwrap();
            db.pragma_update(None, "user_version", version).unwrap();
            // Whatever an unknown format holds goes with it.
            db.execute_batch(
                "CREATE TABLE sigils (body BLOB PRIMARY KEY) WITHOUT ROWID;
                 CREATE VIEW newest AS SELECT MAX(id) FROM batches;
                 UPDATE progress SET offset=7;",
            )
            .unwrap();
            drop(db);
            let index = Index::open(Some(&dir), Sequencing::Validator).unwrap();
            assert_eq!(index.offset().unwrap(), 0, "the whole log is replayed");
            assert_eq!(index.body_bytes(), 0);
            assert!(index.watched::<serde_json::Value>().is_empty());
            let (format, objects): (u32, u32) = index
                .0
                .query_row(
                    "SELECT (SELECT user_version FROM pragma_user_version),COUNT(*) FROM sqlite_master WHERE name IN ('sigils','newest')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((format, objects), (INDEX_FORMAT, 0));
            drop(index);
            assert_eq!(
                std::fs::read(&log).unwrap(),
                b"signed audit log must survive"
            );
            assert_eq!(
                std::fs::read(&queue).unwrap(),
                b"pending signed state must survive"
            );
            for suffix in ["-wal", "-shm"] {
                let _ = std::fs::remove_file(dir.join(format!("publisher-index.sqlite{suffix}")));
            }
            std::fs::write(&path, b"corrupt cache").unwrap();
            assert!(Index::open(Some(&dir), Sequencing::Validator).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), b"corrupt cache");
            assert_eq!(
                std::fs::read(&log).unwrap(),
                b"signed audit log must survive"
            );
            assert_eq!(
                std::fs::read(&queue).unwrap(),
                b"pending signed state must survive"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn carrier_keys_ignore_recursive_object_member_order_on_broadcast_and_reopen() {
        #[derive(Serialize)]
        struct Left {
            z: u32,
            a: u32,
        }
        #[derive(Serialize)]
        struct Right {
            a: u32,
            z: u32,
        }
        let left = Left { z: 2, a: 1 };
        let right = Right { a: 1, z: 2 };
        assert_ne!(
            serde_json::to_string(&left).unwrap(),
            serde_json::to_string(&right).unwrap()
        );
        assert_eq!(carrier_key(&left).unwrap(), carrier_key(&right).unwrap());
        let (dir, _, _) = populated_index("canonical-carriers");
        let db = Connection::open(dir.join("publisher-index.sqlite")).unwrap();
        db.execute(
            "INSERT INTO batches(id,bid,body,handles) VALUES (4,?,X'04',?)",
            params![
                hex::encode([4; 32]),
                format!("[{}]", serde_json::to_string(&left).unwrap())
            ],
        )
        .unwrap();
        drop(db);
        let mut index = Index::open(Some(&dir), Sequencing::Validator).unwrap();
        index
            .apply::<serde_json::Value>(
                Event::Broadcast {
                    bid: hex::encode([4; 32]),
                    handle: serde_json::to_value(&left).unwrap(),
                },
                0,
            )
            .unwrap();
        assert_eq!(
            index.carried(&right),
            Some(vec![4]),
            "indexed lookup ignores member order"
        );
        let first: std::collections::HashMap<String, serde_json::Value> = [
            ("nested".into(), serde_json::json!({"z":2,"a":1})),
            ("array".into(), serde_json::json!([{"q":4,"b":3}])),
        ]
        .into_iter()
        .collect();
        let second: std::collections::HashMap<String, serde_json::Value> = first
            .iter()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        assert_eq!(first, second);
        index
            .apply::<std::collections::HashMap<String, serde_json::Value>>(
                Event::Broadcast {
                    bid: hex::encode([4; 32]),
                    handle: first,
                },
                1,
            )
            .unwrap();
        assert_eq!(
            index.carried(&second),
            Some(vec![4]),
            "broadcast and lookup share canonical object keys"
        );
        drop(index);
        let reopened = Index::open(Some(&dir), Sequencing::Validator).unwrap();
        assert_eq!(reopened.carried(&second), Some(vec![4]));
        assert_eq!(reopened.carried(&right), Some(vec![4]));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The summary from [`Index::listing`] itself, by the same rule.
    fn summary_from_listing(index: &Index) -> Summary {
        let rows = index.listing::<String>(None, usize::MAX);
        let open: Vec<_> = rows
            .iter()
            .filter(|row| !matches!(row.posting, Posting::Landed { .. }))
            .map(|row| (row.block.ordinal, row.posting == Posting::Sequenced))
            .collect();
        Summary {
            newest: rows.first().map_or(0, |row| row.block.ordinal),
            open: open.len() as u64,
            oldest_open: open.last().copied(),
        }
    }

    /// The summary agrees with the listing whatever each batch went
    /// through: blocks in no batch, posted, landed, landed out of order
    /// ahead of an older batch, and landed then dropped by a reorganisation.
    #[test]
    fn the_summary_agrees_with_the_listing() {
        use glass_core::ledger::{Ledger, LedgerConfig, Pruned};
        use glass_core::parameters::Consensus;
        use glass_core::testing::{sigil_anchored, test_validator};
        let mut ledger = Ledger::<Pruned>::new(LedgerConfig {
            consensus: Consensus::new(8, 8).with_sequencing(Sequencing::Validator),
            validator: Some(test_validator().service_key()),
            ..LedgerConfig::new(8)
        });
        let mut index = Index::open(None, Sequencing::Validator).unwrap();
        let check = |index: &Index, expected: Summary| {
            assert_eq!(index.summary(), expected);
            assert_eq!(summary_from_listing(index), expected);
        };
        check(
            &index,
            Summary {
                newest: 0,
                open: 0,
                oldest_open: None,
            },
        );
        let mut blocks = Vec::new();
        for i in 1..=6 {
            let block = ledger
                .sequence_block(&[sigil_anchored(i, ledger.tip())], &test_validator())
                .unwrap()
                .expect("a block of one live sigil");
            let event = Event::<String>::Sequenced {
                block: hex::encode(block.encode()),
            };
            index.apply(event, 0).unwrap();
            blocks.push(block);
        }
        check(
            &index,
            Summary {
                newest: 6,
                open: 6,
                oldest_open: Some((1, true)),
            },
        );
        let publish = |index: &mut Index, ordinals: &[usize]| {
            let held: Vec<_> = ordinals.iter().map(|o| &blocks[o - 1]).collect();
            let bytes = Batch::encode_blocks(&held, &ledger);
            let event = Event::<String>::Published {
                bytes: hex::encode(&bytes),
            };
            index.apply(event, 0).unwrap();
            hex::encode(hash(Untagged, &[&bytes]))
        };
        let land = |index: &mut Index, bid: &str, height| {
            let bid = bid.to_string();
            let landed = Event::<String>::Landed {
                bid: bid.clone(),
                height,
            };
            index.apply(landed, 0).unwrap();
            let ingested = Event::<String>::Ingested {
                bid,
                refused: None,
                accepted: None,
            };
            index.apply(ingested, 0).unwrap();
        };
        let first = publish(&mut index, &[1, 2]);
        let reorged = publish(&mut index, &[3]);
        // Block 4's batch stays posted.
        publish(&mut index, &[4]);
        let later = publish(&mut index, &[5]);
        check(
            &index,
            Summary {
                newest: 6,
                open: 6,
                oldest_open: Some((1, false)),
            },
        );
        land(&mut index, &first, 10);
        land(&mut index, &reorged, 12);
        // The newer batch lands ahead of the older one.
        land(&mut index, &later, 11);
        check(
            &index,
            Summary {
                newest: 6,
                open: 2,
                oldest_open: Some((4, false)),
            },
        );
        // A reorganisation drops the landing of block 3's batch only.
        index.apply::<String>(Event::Reorg { fork: 11 }, 0).unwrap();
        check(
            &index,
            Summary {
                newest: 6,
                open: 3,
                oldest_open: Some((3, false)),
            },
        );
    }

    #[test]
    fn production_hot_queries_use_carrier_active_and_landing_indexes() {
        let (dir, string_handle, _) = populated_index("query-plans");
        let index = Index::open(Some(&dir), Sequencing::Validator).unwrap();
        // These constants are the exact SQL used by carried(), watched(), and
        // needs_reconcile(), so changing a production query changes this test.
        let carried = plan(
            &index.0,
            CARRIED_QUERY,
            [serde_json::to_string(&string_handle).unwrap()],
        );
        assert!(
            carried
                .iter()
                .any(|p| p.contains("SEARCH carriers") && p.contains("handle=?")),
            "{carried:?}"
        );
        assert!(
            carried
                .iter()
                .any(|p| p.contains("SEARCH batches USING INTEGER PRIMARY KEY")),
            "{carried:?}"
        );
        assert!(!carried.iter().any(|p| p.contains("SCAN")), "{carried:?}");
        for watched in [
            plan(&index.0, WATCHED_RECENT_QUERY, [WATCHED_RECENT as i64]),
            plan(&index.0, WATCHED_PAGE_QUERY, [0, i64::MAX, 16]),
        ] {
            assert!(
                watched
                    .iter()
                    .any(|p| p.contains("USING INDEX watched_active")),
                "{watched:?}"
            );
            assert!(
                !watched.iter().any(|p| p.contains("TEMP B-TREE")),
                "{watched:?}"
            );
        }
        let above = plan(&index.0, RECONCILE_ABOVE_QUERY, [10]);
        assert!(
            above
                .iter()
                .any(|p| p.contains("SEARCH batches") && p.contains("landed_height")),
            "{above:?}"
        );
        assert!(
            above.iter().any(|p| p.contains("carrier_scans")),
            "{above:?}"
        );
        // A retry's carrier lookup reads one batch's carriers, not them all.
        let carriers = plan(&index.0, CURRENT_CARRIERS_QUERY, ["00"]);
        assert!(
            carriers.iter().any(|p| p.contains("carrier_batches")),
            "{carriers:?}"
        );
        assert!(!carriers.iter().any(|p| p.contains("SCAN")), "{carriers:?}");
        // The summary reads the open batches and unposted blocks by their
        // indexes, never the settled history.
        let summary = plan(&index.0, SUMMARY_QUERY, []);
        assert!(
            summary.iter().any(|p| p.contains("watched_active")),
            "{summary:?}"
        );
        assert!(
            summary.iter().any(|p| p.contains("unposted")),
            "{summary:?}"
        );
        assert!(
            !summary.iter().any(|p| p.starts_with("SCAN")
                && p != "SCAN open"
                && !p.contains("watched_active")),
            "{summary:?}"
        );
        let any = plan(&index.0, RECONCILE_ANY_QUERY, []);
        assert!(any.iter().any(|p| p.contains("landed_height")), "{any:?}");
        assert!(any.iter().any(|p| p.contains("carrier_scans")), "{any:?}");
        assert!(index.watched::<serde_json::Value>().is_empty());
        index
            .0
            .execute("UPDATE batches SET ingested=0 WHERE id=2", [])
            .unwrap();
        let active = index.watched::<serde_json::Value>();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1, vec![1]);
        drop(index);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn out_of_order_landings_and_reconciliation_maintain_the_indexed_maximum() {
        let (dir, _, _) = populated_index("reconcile-max");
        let mut index = Index::open(Some(&dir), Sequencing::Validator).unwrap();
        let bid = hex::encode([0; 32]);
        index
            .apply::<String>(
                Event::Landed {
                    bid: bid.clone(),
                    height: 8,
                },
                1,
            )
            .unwrap();
        assert!(
            index.needs_reconcile(Some(8)).unwrap(),
            "older high landing still matters"
        );
        index
            .apply::<String>(Event::Reconciled { through: Some(8) }, 2)
            .unwrap();
        assert!(!index.needs_reconcile(Some(8)).unwrap());
        assert!(index.needs_reconcile(Some(7)).unwrap());
        index.apply::<String>(Event::Reorg { fork: 4 }, 3).unwrap();
        assert_eq!(
            index
                .0
                .query_row("SELECT max_landing FROM batches WHERE bid=?", [&bid], |r| r
                    .get::<_, Option<u32>>(0))
                .unwrap(),
            Some(3)
        );
        assert!(!index.needs_reconcile(Some(4)).unwrap());
        assert!(index.needs_reconcile(None).unwrap());
        index
            .apply::<String>(Event::Reconciled { through: None }, 4)
            .unwrap();
        assert!(!index.needs_reconcile(None).unwrap());
        assert_eq!(
            index.watched::<serde_json::Value>().len(),
            2,
            "only batches losing known landings are watched"
        );
        // A carrier scanned above the cursor needs reconciling too, which
        // drops its scan; as the current generation's, it is a handle.
        index
            .apply::<String>(
                Event::Carried {
                    bid: bid.clone(),
                    handle: "carrier".into(),
                    generation: 1,
                    height: 6,
                },
                5,
            )
            .unwrap();
        assert_eq!(index.current_carriers([0; 32]), ["carrier"]);
        assert!(
            !index.has_handle([0; 32], &"carrier"),
            "kept apart from typed handles"
        );
        assert!(
            index.needs_reconcile(Some(5)).unwrap(),
            "a carrier scan above"
        );
        assert_eq!(index.carrier_generation("carrier", [0; 32]), Some(1));
        assert_eq!(index.carrier_generation("carrier", [1; 32]), None);
        // A carrier of another payload under the same txid keeps its own.
        index
            .apply::<String>(
                Event::Carried {
                    bid: hex::encode([1; 32]),
                    handle: "carrier".into(),
                    generation: 2,
                    height: 7,
                },
                5,
            )
            .unwrap();
        assert_eq!(index.carrier_generation("carrier", [0; 32]), Some(1));
        assert_eq!(index.carrier_generation("carrier", [1; 32]), Some(2));
        assert_eq!(index.carrier_scanned("carrier", [0; 32]), Some(6));
        assert_eq!(index.carrier_scanned("carrier", [1; 32]), Some(7));
        assert_eq!(index.carrier_scanned("carrier", [2; 32]), None);
        index
            .apply::<String>(Event::Reconciled { through: Some(5) }, 6)
            .unwrap();
        assert!(!index.needs_reconcile(Some(5)).unwrap());
        assert_eq!(index.carrier_scanned("carrier", [0; 32]), None);
        assert_eq!(index.carrier_scanned("carrier", [1; 32]), None);
        drop(index);
        let reopened = Index::open(Some(&dir), Sequencing::Validator).unwrap();
        assert!(!reopened.needs_reconcile(None).unwrap());
        assert_eq!(reopened.offset().unwrap(), 6);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
